// v2p — push-to-talk dictation.
// Hold Right Ctrl, speak, release → transcribed and pasted into the active app.

use clap::{Parser, Subcommand};
use cpal::traits::HostTrait;
use std::path::Path;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

mod daemon;
mod listener;
mod perms;

#[derive(Parser)]
#[command(
    name = "v2p",
    version,
    about = "Push-to-talk dictation: hold Right Ctrl, speak, release — text is transcribed and pasted into the active application"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run everything (daemon + keyboard listener) — the normal way to start
    Run {
        #[arg(short, long, default_value = "en")]
        language: String,
    },
    /// Run the daemon only: audio, transcription, clipboard, tray
    Daemon {
        #[arg(short, long, default_value = "en")]
        language: String,
    },
    /// Run the keyboard listener only (needs access to /dev/input and /dev/uinput)
    Listen,
    /// Check permissions and report what's missing
    Doctor,
}

fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Run { language } => run(language),
        Cmd::Daemon { language } => {
            let shutdown = Arc::new(AtomicBool::new(false));
            daemon::run(&language, shutdown)
        }
        Cmd::Listen => listener::run(),
        Cmd::Doctor => {
            doctor();
            Ok(())
        }
    }
}

fn run(language: String) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let exe = std::env::current_exe()
        .map_err(|e| format!("cannot resolve own binary path: {e}"))?;

    let shutdown = Arc::new(AtomicBool::new(false));
    ctrlc::set_handler({
        let shutdown = shutdown.clone();
        move || {
            shutdown.store(true, Ordering::SeqCst);
        }
    })
    .map_err(|e| format!("ctrlc handler: {e}"))?;

    // Daemon runs on a worker thread; main thread supervises the listener.
    let daemon = std::thread::spawn({
        let shutdown = shutdown.clone();
        move || daemon::run(&language, shutdown)
    });

    let mut listener = match Listener::start(&exe) {
        Ok(l) => l,
        Err(e) => {
            shutdown.store(true, Ordering::SeqCst);
            let _ = daemon.join();
            return Err(e.into());
        }
    };

    // Without a listener the app is useless, so if it ever stops, stop the
    // daemon too rather than sitting there ignoring the hotkey.
    let mut listener_error = None;
    while !shutdown.load(Ordering::SeqCst) && !daemon.is_finished() {
        if let Some(reason) = listener.stopped() {
            // Ctrl+C reaches a sudo child as well; let our handler run first.
            std::thread::sleep(Duration::from_millis(100));
            if !shutdown.swap(true, Ordering::SeqCst) {
                eprintln!("{reason} - shutting down");
                listener_error = Some(reason);
            }
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }

    let result = daemon.join();
    listener.stop();
    result.map_err(|_| "daemon thread panicked")??;
    match listener_error {
        Some(reason) => Err(reason.into()),
        None => Ok(()),
    }
}

/// The keyboard listener, either in-process or as a `sudo v2p listen` child.
enum Listener {
    Thread(Option<JoinHandle<Result<(), String>>>),
    Sudo(Child),
}

impl Listener {
    fn start(exe: &Path) -> Result<Self, String> {
        if perms::ok() {
            eprintln!("Keyboard access OK — listener runs in-process");
            return Ok(Self::Thread(Some(std::thread::spawn(|| {
                listener::run().map_err(|e| e.to_string())
            }))));
        }
        eprintln!(
            "No keyboard access (evdev/uinput) — starting listener with sudo.\n\
             Run ./install.sh once to grant access and drop the need for sudo."
        );
        Command::new("sudo")
            .arg(exe)
            .arg("listen")
            .spawn()
            .map(Self::Sudo)
            .map_err(|e| format!("failed to start 'sudo {exe:?} listen': {e}"))
    }

    /// Why the listener stopped, or `None` while it is still running.
    fn stopped(&mut self) -> Option<String> {
        match self {
            Self::Thread(handle) => {
                if !handle.as_ref()?.is_finished() {
                    return None;
                }
                Some(match handle.take()?.join() {
                    Ok(Ok(())) => "listener stopped".into(),
                    Ok(Err(e)) => format!("listener error: {e}"),
                    Err(_) => "listener thread panicked".into(),
                })
            }
            Self::Sudo(child) => match child.try_wait() {
                Ok(None) => None,
                Ok(Some(status)) => Some(format!("listener exited ({status})")),
                Err(e) => Some(format!("cannot monitor listener: {e}")),
            },
        }
    }

    /// Stops a sudo child. We may not signal a root process, so ask it over
    /// UDP, and never wait indefinitely. An in-process thread ends with us.
    fn stop(&mut self) {
        let Self::Sudo(child) = self else { return };
        for _ in 0..20 {
            if !matches!(child.try_wait(), Ok(None)) {
                return;
            }
            listener::request_quit();
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = child.kill();
        eprintln!(
            "listener did not stop; it may still be running (pid {})",
            child.id()
        );
    }
}

fn doctor() {
    println!("v2p {}", env!("CARGO_PKG_VERSION"));
    println!();

    // Keyboard devices
    let kbs = listener::find_keyboards();
    println!(
        "{} keyboard devices found: {}",
        if kbs.is_empty() { "[!!]" } else { "[ok]" },
        if kbs.is_empty() {
            "none".to_string()
        } else {
            kbs.join(", ")
        }
    );

    // evdev read access
    let evdev_ok = perms::evdev_readable();
    println!(
        "{} /dev/input read access (Right Ctrl detection)",
        if evdev_ok { "[ok]" } else { "[!!]" }
    );

    // uinput write access
    let uinput_ok = perms::uinput_writable();
    println!(
        "{} /dev/uinput write access (Ctrl+V injection)",
        if uinput_ok { "[ok]" } else { "[!!]" }
    );

    // Audio
    let audio_ok = cpal::default_host()
        .default_input_device()
        .is_some();
    println!(
        "{} audio input device",
        if audio_ok { "[ok]" } else { "[!!]" }
    );

    // Clipboard tools
    let wl = which("wl-copy");
    let xclip = which("xclip");
    println!(
        "{} wl-copy (Wayland clipboard): {}",
        if wl.is_some() { "[ok]" } else { "[--]" },
        wl.as_deref().unwrap_or("not installed")
    );
    println!(
        "{} xclip (X11 fallback): {}",
        if xclip.is_some() { "[ok]" } else { "[--]" },
        xclip.as_deref().unwrap_or("not installed")
    );

    // Display server (tray)
    let display = std::env::var("DISPLAY").ok();
    let wayland = std::env::var("WAYLAND_DISPLAY").ok();
    println!(
        "{} display server for tray (DISPLAY={}, WAYLAND_DISPLAY={})",
        if display.is_some() || wayland.is_some() { "[ok]" } else { "[--]" },
        display.as_deref().unwrap_or("none"),
        wayland.as_deref().unwrap_or("none")
    );

    println!();
    if !evdev_ok || !uinput_ok {
        println!("Run ./install.sh once, then log out and back in, to fix device access.");
    }
    if !audio_ok {
        println!("No input device found — check your microphone / ALSA setup.");
    }
    if !evdev_ok || !uinput_ok || !audio_ok {
        std::process::exit(1);
    }
    println!("All good — ready to run. Start with: v2p run");
}

fn which(cmd: &str) -> Option<String> {
    Command::new("which").arg(cmd).output().ok().map(|o| {
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }).filter(|s| !s.is_empty())
}
