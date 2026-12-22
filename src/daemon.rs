// v2p daemon — user-space process: audio capture, Whisper STT, clipboard, tray.

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::io::{Read, Write};
use std::net::UdpSocket;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use whisper_rs::{
    FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters, WhisperError,
};

const UDP_CMD_PORT: u16 = 5005;
const UDP_PASTE_PORT: u16 = 5006;
const SAMPLE_RATE: u32 = 16000;
const CHANNELS: u16 = 1;
const MIN_SAMPLES: usize = 1600;
const MODEL_BASE_URL: &str =
    "https://huggingface.co/ggerganov/whisper.cpp/resolve/main";

// ── Tray colors ────────────────────────────────────────────────────────────

const COL_READY: [u8; 3] = [0x2e, 0xcc, 0x71]; // green
const COL_REC: [u8; 3] = [0xe7, 0x4c, 0x3c]; // red
const COL_BUSY: [u8; 3] = [0xf1, 0xc4, 0x0f]; // yellow

// ── Model ──────────────────────────────────────────────────────────────────

struct LangCfg {
    model_file: &'static str,
    whisper_lang: &'static str,
}

fn lang_cfg(lang: &str) -> Option<LangCfg> {
    match lang {
        "en" => Some(LangCfg {
            model_file: "ggml-tiny.en.bin",
            whisper_lang: "en",
        }),
        "fr" => Some(LangCfg {
            model_file: "ggml-tiny.bin",
            whisper_lang: "fr",
        }),
        _ => None,
    }
}

fn model_dir() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(".local/share/voice2prompt/models")
}

fn download_model(model_file: &str, dest: &Path) -> Result<(), String> {
    eprint!("Downloading {model_file}: ");
    download_file(&format!("{MODEL_BASE_URL}/{model_file}"), dest)
}

/// Downloads to `<dest>.part` and renames only once complete, so an
/// interrupted download is never mistaken for a usable file.
fn download_file(url: &str, dest: &Path) -> Result<(), String> {
    let mut part = dest.as_os_str().to_owned();
    part.push(".part");
    let part = PathBuf::from(part);

    let result = fetch_to(url, &part)
        .and_then(|()| std::fs::rename(&part, dest).map_err(|e| format!("rename: {e}")));
    if result.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    result
}

fn fetch_to(url: &str, path: &Path) -> Result<(), String> {
    let resp = ureq::get(url).call().map_err(|e| format!("HTTP: {e}"))?;
    let total: Option<u64> = resp.header("Content-Length").and_then(|v| v.parse().ok());
    let mut reader = resp.into_reader();
    let mut file = std::fs::File::create(path).map_err(|e| format!("create: {e}"))?;

    let mut done: u64 = 0;
    let mut buf = [0u8; 8192];
    loop {
        let n = reader.read(&mut buf).map_err(|e| format!("read: {e}"))?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n]).map_err(|e| format!("write: {e}"))?;
        done += n as u64;
        if let Some(total) = total.filter(|t| *t > 0) {
            eprint!("\r  {}%", done * 100 / total);
        }
    }
    eprintln!();

    if let Some(total) = total {
        if done != total {
            return Err(format!("incomplete download: {done} of {total} bytes"));
        }
    }
    file.sync_all().map_err(|e| format!("sync: {e}"))
}

// ── Tray icon ──────────────────────────────────────────────────────────────

fn make_icon(rgb: [u8; 3]) -> tray_icon::Icon {
    // Filled circle with dark border ring on transparent background,
    // legible at 16px in the GNOME top bar.
    let sz = 64usize;
    let c = (sz as f32 - 1.0) / 2.0;
    let r_out = c - 1.0;
    let r_in = r_out - 7.0;
    let mut px = Vec::with_capacity(sz * sz * 4);
    for y in 0..sz {
        for x in 0..sz {
            let dx = x as f32 - c;
            let dy = y as f32 - c;
            let d = (dx * dx + dy * dy).sqrt();
            if d <= r_in {
                px.extend([rgb[0], rgb[1], rgb[2], 255]);
            } else if d <= r_out {
                px.extend([rgb[0] / 3, rgb[1] / 3, rgb[2] / 3, 255]);
            } else {
                px.extend([0, 0, 0, 0]);
            }
        }
    }
    tray_icon::Icon::from_rgba(px, sz as u32, sz as u32).expect("icon")
}

/// Sends (color, tooltip) state updates to the tray thread.
/// Quitting from the tray menu sets `shutdown` so the main loop can clean up
/// (kill the sudo listener child) instead of hard-exiting the process.
fn spawn_tray_thread(
    shutdown: Arc<AtomicBool>,
) -> std::sync::mpsc::Sender<([u8; 3], &'static str)> {
    use tray_icon::menu::{Menu, MenuEvent, MenuItem};
    let (tx, rx) = std::sync::mpsc::channel::<([u8; 3], &'static str)>();

    std::thread::spawn(move || {
        if let Err(e) = gtk::init() {
            eprintln!("Tray: GTK init failed ({e}) - no tray icon");
            return;
        }
        let menu = Menu::new();
        let quit_item = MenuItem::new("Quit Voice2Prompt", true, None);
        let _ = menu.append(&quit_item);

        let tray = match tray_icon::TrayIconBuilder::new()
            .with_tooltip("Voice2Prompt - ready")
            .with_icon(make_icon(COL_READY))
            .with_menu(Box::new(menu))
            .build()
        {
            Ok(t) => t,
            Err(e) => {
                eprintln!("Tray: failed to create icon: {e}");
                return;
            }
        };
        eprintln!("Tray icon registered");

        let quit_id = quit_item.id().clone();
        let menu_rx = MenuEvent::receiver();
        loop {
            while let Ok((rgb, tip)) = rx.try_recv() {
                let _ = tray.set_icon(Some(make_icon(rgb)));
                let _ = tray.set_tooltip(Some(tip));
            }
            while let Ok(ev) = menu_rx.try_recv() {
                if ev.id == quit_id {
                    shutdown.store(true, Ordering::SeqCst);
                }
            }
            gtk::main_iteration_do(false);
            std::thread::sleep(Duration::from_millis(50));
        }
    });
    tx
}

// ── Audio ──────────────────────────────────────────────────────────────────

fn open_audio_stream(
    recording: Arc<AtomicBool>,
    buffer: Arc<Mutex<Vec<i16>>>,
) -> Result<cpal::Stream, String> {
    let host = cpal::default_host();
    let device = host
        .default_input_device()
        .ok_or_else(|| "no input device".to_string())?;
    let config = cpal::StreamConfig {
        channels: CHANNELS,
        sample_rate: cpal::SampleRate(SAMPLE_RATE),
        buffer_size: cpal::BufferSize::Default,
    };
    let stream = device
        .build_input_stream::<i16, _, _>(
            &config,
            move |data: &[i16], _: &cpal::InputCallbackInfo| {
                if recording.load(Ordering::Relaxed) {
                    if let Ok(mut buf) = buffer.lock() {
                        buf.extend_from_slice(data);
                    }
                }
            },
            move |err| eprintln!("Audio error: {err}"),
            None,
        )
        .map_err(|e| format!("audio stream: {e}"))?;
    stream.play().map_err(|e| format!("play: {e}"))?;
    Ok(stream)
}

// ── Transcription ──────────────────────────────────────────────────────────

/// Returns `Ok(None)` when no speech was detected.
fn transcribe(
    ctx: &WhisperContext,
    lang: &str,
    samples: &[i16],
) -> Result<Option<String>, WhisperError> {
    let f32s: Vec<f32> = samples.iter().map(|&s| s as f32 / 32768.0).collect();

    let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
    params.set_language(Some(lang));
    params.set_n_threads(4);
    params.set_print_progress(false);
    params.set_print_realtime(false);
    params.set_print_timestamps(false);
    params.set_no_context(true);
    params.set_suppress_blank(true);

    let mut state = ctx.create_state()?;
    state.full(params, &f32s)?;

    let n = state.full_n_segments()?;
    let parts: Vec<String> = (0..n)
        .filter_map(|i| {
            let s = state.full_get_segment_text(i).ok()?;
            let t = s.trim().to_string();
            if t.is_empty() { None } else { Some(t) }
        })
        .collect();
    Ok(if parts.is_empty() { None } else { Some(parts.join(" ")) })
}

// ── Clipboard ──────────────────────────────────────────────────────────────

/// Feeds `text` to a clipboard tool; true only if it reports success.
fn copy_with(cmd: &str, args: &[&str], text: &str) -> bool {
    let mut child = match Command::new(cmd).args(args).stdin(Stdio::piped()).spawn() {
        Ok(child) => child,
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                eprintln!("Clipboard: cannot run {cmd}: {e}");
            }
            return false;
        }
    };
    // `take` drops stdin after writing, so the tool sees EOF.
    let written = child.stdin.take().unwrap().write_all(text.as_bytes());
    match (child.wait(), written) {
        (Ok(status), Ok(())) if status.success() => true,
        (Ok(status), Ok(())) => {
            eprintln!("Clipboard: {cmd} failed ({status})");
            false
        }
        (Err(e), _) | (_, Err(e)) => {
            eprintln!("Clipboard: {cmd} failed: {e}");
            false
        }
    }
}

fn copy_clip(text: &str) -> bool {
    // wl-copy first (Wayland)
    if copy_with("wl-copy", &[], text) {
        return true;
    }
    // arboard (X11 / native)
    let ok = std::panic::catch_unwind(|| {
        arboard::Clipboard::new()
            .and_then(|mut cb| cb.set_text(text))
            .is_ok()
    });
    if let Ok(true) = ok {
        return true;
    }
    // xclip fallback
    if copy_with("xclip", &["-selection", "clipboard"], text) {
        return true;
    }
    eprintln!("Clipboard: all backends failed, not pasting - install wl-clipboard");
    false
}

// ── PASTE command ──────────────────────────────────────────────────────────

fn send_paste() {
    if let Ok(sock) = UdpSocket::bind("127.0.0.1:0") {
        let _ = sock.send_to(b"PASTE", ("127.0.0.1", UDP_PASTE_PORT));
    }
}

// ── Main entry (called from `v2p run` and `v2p daemon`) ────────────────────

pub fn run(
    language: &str,
    shutdown: Arc<AtomicBool>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let cfg = lang_cfg(language)
        .ok_or_else(|| format!("unsupported lang '{language}'"))?;

    // Model
    let model_dir = model_dir();
    std::fs::create_dir_all(&model_dir)?;
    let model_path = model_dir.join(cfg.model_file);
    if !model_path.exists() {
        download_model(cfg.model_file, &model_path)?;
    }

    eprintln!("Loading model ...");
    let whisper_ctx = {
        let ctx = WhisperContext::new_with_params(
            model_path.to_str().unwrap(),
            WhisperContextParameters::default(),
        )?;
        eprintln!("Model loaded");
        Arc::new(ctx)
    };

    // Tray icon (background thread, silently skips if no display)
    let tray_tx = spawn_tray_thread(shutdown.clone());

    // Shared state
    let recording = Arc::new(AtomicBool::new(false));
    let audio_buf: Arc<Mutex<Vec<i16>>> = Arc::new(Mutex::new(Vec::new()));

    // Audio stream
    let _stream = open_audio_stream(recording.clone(), audio_buf.clone())?;

    // UDP listener
    let sock = UdpSocket::bind(format!("127.0.0.1:{UDP_CMD_PORT}"))
        .map_err(|e| {
            format!(
                "cannot bind UDP :{UDP_CMD_PORT} ({e}) - is another v2p already running?"
            )
        })?;
    sock.set_read_timeout(Some(Duration::from_millis(50)))?;

    eprintln!("Ready - hold Right Ctrl to record");
    let _ = tray_tx.send((COL_READY, "Voice2Prompt - ready"));

    let mut udp_buf = [0u8; 64];

    loop {
        if shutdown.load(Ordering::SeqCst) {
            break;
        }
        match sock.recv_from(&mut udp_buf) {
            Ok((len, _)) => {
                let cmd = String::from_utf8_lossy(&udp_buf[..len]);
                match cmd.trim() {
                    "START" => {
                        recording.store(true, Ordering::SeqCst);
                        audio_buf.lock().unwrap().clear();
                        eprint!("\rRecording ... ");
                        let _ = tray_tx.send((COL_REC, "Voice2Prompt - recording..."));
                    }
                    "STOP" => {
                        recording.store(false, Ordering::SeqCst);
                        let _ = tray_tx.send((COL_BUSY, "Voice2Prompt - transcribing..."));

                        let samples: Vec<i16> = {
                            let mut buf = audio_buf.lock().unwrap();
                            std::mem::take(&mut *buf)
                        };

                        if samples.len() < MIN_SAMPLES {
                            eprintln!("\rToo short, skipped                ");
                            let _ = tray_tx.send((COL_READY, "Voice2Prompt - ready"));
                            continue;
                        }

                        eprint!("\rTranscribing ...                     ");

                        // A failed transcription must not take the daemon down.
                        let text = match transcribe(&whisper_ctx, cfg.whisper_lang, &samples) {
                            Ok(text) => text,
                            Err(e) => {
                                eprintln!("\rTranscription failed: {e}");
                                let _ = tray_tx.send((COL_READY, "Voice2Prompt - ready"));
                                eprintln!("Ready - hold Right Ctrl to record");
                                continue;
                            }
                        };

                        if let Some(ref t) = text {
                            eprintln!("\rTranscribed: {t}");
                            let paste = format!("{} ", t.trim());
                            if copy_clip(&paste) {
                                std::thread::sleep(Duration::from_millis(150));
                                send_paste();
                                // let the injected paste land before printing
                                std::thread::sleep(Duration::from_millis(200));
                                eprintln!("\nPasted.");
                            }
                        } else {
                            eprintln!("\rNo speech detected");
                        }

                        let _ = tray_tx.send((COL_READY, "Voice2Prompt - ready"));
                        eprintln!("Ready - hold Right Ctrl to record");
                    }
                    _ => {}
                }
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) => {
                eprintln!("UDP error: {e}");
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serves one canned HTTP response and returns its URL.
    fn serve(response: &'static str) -> String {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/m.bin", l.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            let _ = c.read(&mut [0u8; 1024]);
            c.write_all(response.as_bytes()).unwrap();
        });
        url
    }

    fn temp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("v2p-test-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn clipboard_tool_must_succeed() {
        assert!(copy_with("sh", &["-c", "cat >/dev/null"], "hi"));
        assert!(!copy_with("sh", &["-c", "cat >/dev/null; exit 1"], "hi"));
        assert!(!copy_with("v2p-no-such-tool", &[], "hi"));
    }

    #[test]
    fn complete_download_is_kept() {
        let dir = temp_dir("complete");
        let dest = dir.join("m.bin");
        let url = serve("HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello");
        download_file(&url, &dest).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"hello");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn interrupted_download_leaves_nothing() {
        let dir = temp_dir("interrupted");
        let url = serve("HTTP/1.1 200 OK\r\nContent-Length: 500\r\n\r\nhello");
        assert!(download_file(&url, &dir.join("m.bin")).is_err());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
