// v2p listener — reads /dev/input/event* keyboards, monitors Right Ctrl,
// sends START/STOP to the daemon, simulates Ctrl+V on PASTE, exits on QUIT.
// Needs read access to event devices and write access to /dev/uinput
// (input group via udev rule, or root).

use evdev::{
    raw_stream::RawDevice,
    uinput::VirtualDevice,
    AttributeSet, InputEvent, KeyCode, KeyEvent, SynchronizationCode,
    SynchronizationEvent,
};
use nix::fcntl::{fcntl, FcntlArg, OFlag};
use std::collections::HashSet;
use std::io::ErrorKind;
use std::net::UdpSocket;
use std::os::fd::AsRawFd;
use std::os::unix::fs::DirEntryExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const UDP_CMD_PORT: u16 = 5005;
const UDP_PASTE_PORT: u16 = 5006;

const UINPUT_NAME: &str = "v2p-ctrl-v";
const RESCAN_INTERVAL: Duration = Duration::from_secs(2);

/// Device nodes under /dev/input, with their inode: a replugged device may get
/// the same path back, but always a new inode.
fn event_nodes() -> Vec<(PathBuf, u64)> {
    let Ok(dir) = std::fs::read_dir("/dev/input") else {
        return Vec::new();
    };
    dir.flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("event"))
        .map(|e| (e.path(), e.ino()))
        .collect()
}

fn is_keyboard(dev: &RawDevice) -> bool {
    dev.name() != Some(UINPUT_NAME)
        && dev.supported_keys().is_some_and(|keys| {
            keys.contains(KeyCode::KEY_A)
                || keys.contains(KeyCode::KEY_ENTER)
                || keys.contains(KeyCode::KEY_SPACE)
        })
}

pub fn find_keyboards() -> Vec<String> {
    event_nodes()
        .into_iter()
        .filter(|(path, _)| RawDevice::open(path).is_ok_and(|d| is_keyboard(&d)))
        .map(|(path, _)| path.to_string_lossy().to_string())
        .collect()
}

fn set_nonblocking(dev: &RawDevice) -> nix::Result<()> {
    let fd = dev.as_raw_fd();
    let flags = OFlag::from_bits_retain(fcntl(fd, FcntlArg::F_GETFL)?);
    fcntl(fd, FcntlArg::F_SETFL(flags | OFlag::O_NONBLOCK))?;
    Ok(())
}

/// The open keyboards, kept up to date as devices come and go.
#[derive(Default)]
struct Keyboards {
    open: Vec<(PathBuf, RawDevice)>,
    /// Nodes already examined, so each device is only probed once.
    seen: HashSet<(PathBuf, u64)>,
}

impl Keyboards {
    fn rescan(&mut self) {
        let nodes = event_nodes();
        self.seen.retain(|n| nodes.contains(n));
        for node in nodes {
            if self.seen.contains(&node) {
                continue;
            }
            // May fail until udev has set permissions on a new node: retry later.
            let Ok(dev) = RawDevice::open(&node.0) else {
                continue;
            };
            if is_keyboard(&dev) {
                if let Err(e) = set_nonblocking(&dev) {
                    eprintln!("Cannot use {}: {e}", node.0.display());
                    continue;
                }
                eprintln!("Keyboard connected: {}", node.0.display());
                self.open.push((node.0.clone(), dev));
            }
            self.seen.insert(node);
        }
    }

    /// Forgets a failed device; a later rescan may open it again.
    fn remove(&mut self, path: &Path) {
        self.open.retain(|(p, _)| p != path);
        self.seen.retain(|(p, _)| p != path);
    }
}

fn create_uinput_keyboard() -> Option<VirtualDevice> {
    let keys: AttributeSet<KeyCode> =
        [KeyCode::KEY_LEFTCTRL, KeyCode::KEY_V].into_iter().collect();
    let builder = VirtualDevice::builder().ok()?;
    builder
        .name(UINPUT_NAME)
        .with_keys(&keys)
        .ok()?
        .build()
        .ok()
}

fn send_ctrl_v(uinput: &mut VirtualDevice) {
    let down = |code| KeyEvent::new(KeyCode(code), 1);
    let up = |code| KeyEvent::new(KeyCode(code), 0);
    let sync = || SynchronizationEvent::new(SynchronizationCode::SYN_REPORT, 0).into();
    let events: Vec<InputEvent> = vec![
        down(KeyCode::KEY_LEFTCTRL.0).into(),
        down(KeyCode::KEY_V.0).into(),
        sync(),
        up(KeyCode::KEY_V.0).into(),
        up(KeyCode::KEY_LEFTCTRL.0).into(),
        sync(),
    ];
    let _ = uinput.emit(&events);
}

/// Asks a running listener to exit. Needed because an unprivileged `v2p run`
/// is not allowed to signal its `sudo v2p listen` child.
pub fn request_quit() {
    if let Ok(sock) = UdpSocket::bind("127.0.0.1:0") {
        let _ = sock.send_to(b"QUIT", ("127.0.0.1", UDP_PASTE_PORT));
    }
}

pub fn run() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // Virtual uinput keyboard for Ctrl+V injection
    let mut uinput = create_uinput_keyboard().ok_or_else(|| {
        "Cannot create uinput device - check /dev/uinput access (run ./install.sh or use sudo)"
            .to_string()
    })?;

    // UDP sockets
    let cmd_sock = UdpSocket::bind(format!("127.0.0.1:{UDP_PASTE_PORT}")).map_err(|e| {
        format!(
            "cannot bind UDP :{UDP_PASTE_PORT} ({e}) - is another v2p already running?"
        )
    })?;
    cmd_sock.set_read_timeout(Some(Duration::from_millis(50)))?;
    let out_sock = UdpSocket::bind("127.0.0.1:0")?;

    let mut keyboards = Keyboards::default();
    keyboards.rescan();
    if keyboards.open.is_empty() {
        eprintln!("No keyboard found - waiting for one");
    }
    let mut last_scan = Instant::now();

    // The keyboard Right Ctrl is currently held on, if any.
    let mut held_on: Option<PathBuf> = None;
    eprintln!("Listening for Right Ctrl …");
    let mut buf = [0u8; 64];

    loop {
        if last_scan.elapsed() >= RESCAN_INTERVAL {
            keyboards.rescan();
            last_scan = Instant::now();
        }

        // Read keyboard events from all devices
        let mut failed: Vec<PathBuf> = Vec::new();
        for (path, dev) in &mut keyboards.open {
            match dev.fetch_events() {
                Ok(events) => {
                    for ev in events {
                        if ev.event_type().0 != 0x01 {
                            continue;
                        } // EV_KEY only
                        if ev.code() != 97 {
                            continue;
                        } // KEY_RIGHTCTRL
                        match ev.value() {
                            1 if held_on.is_none() => {
                                held_on = Some(path.clone());
                                let _ = out_sock
                                    .send_to(b"START", ("127.0.0.1", UDP_CMD_PORT));
                            }
                            0 if held_on.is_some() => {
                                held_on = None;
                                let _ = out_sock
                                    .send_to(b"STOP", ("127.0.0.1", UDP_CMD_PORT));
                            }
                            _ => {} // auto-repeat
                        }
                    }
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
                Err(e) => {
                    eprintln!("Keyboard disconnected: {} ({e})", path.display());
                    failed.push(path.clone());
                }
            }
        }
        for path in failed {
            keyboards.remove(&path);
            // The release event will never come, so end the recording here.
            if held_on.as_ref() == Some(&path) {
                held_on = None;
                let _ = out_sock.send_to(b"STOP", ("127.0.0.1", UDP_CMD_PORT));
            }
        }

        // Check for PASTE command from daemon
        loop {
            match cmd_sock.recv_from(&mut buf) {
                Ok((len, _)) => {
                    match String::from_utf8_lossy(&buf[..len]).trim() {
                        "PASTE" => send_ctrl_v(&mut uinput),
                        "QUIT" => return Ok(()),
                        _ => {}
                    }
                }
                Err(ref e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) => {
                    eprintln!("UDP error: {e}");
                    break;
                }
            }
        }

        std::thread::sleep(Duration::from_millis(5));
    }
}
