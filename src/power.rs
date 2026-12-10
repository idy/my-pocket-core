//! Asks Gizlet OS's power service to keep the handheld awake and to turn the
//! screen off without sleeping, through `/run/gizlet/power.sock`. Each
//! request holds for as long as the connection is open, so the device goes
//! back to its normal idle timer when the app exits or crashes.
//!
//! Lines to the service: `awake`, `screen off`, `screen on`, `release`,
//! `sleep`. Lines from it: `power` (the power key, while a locked screen
//! holds it) and `battery-low`.

#[cfg(unix)]
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::net::UnixStream;

pub const SOCKET: &str = "/run/gizlet/power.sock";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hold {
    /// The device's own idle timer.
    None,
    /// No dimming and no idle sleep, with the screen on; the power key sleeps.
    Awake,
    /// A locked screen lit: no sleep, and the power key comes to the app.
    Lit,
    /// A locked screen dark: no sleep, the backlight off, the power key the app's.
    ScreenOff,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerEvent {
    PowerKey,
    BatteryLow,
}

pub struct Power {
    #[cfg(unix)]
    stream: Option<UnixStream>,
    hold: Hold,
    /// The service was not there at the last try.
    unavailable: bool,
    pending: Vec<u8>,
}

impl Default for Power {
    fn default() -> Self {
        Self::new()
    }
}

impl Power {
    pub fn new() -> Power {
        Power {
            #[cfg(unix)]
            stream: None,
            hold: Hold::None,
            unavailable: false,
            pending: Vec::new(),
        }
    }

    #[cfg(unix)]
    fn path() -> String {
        std::env::var("GIZLET_POWER_SOCKET").unwrap_or_else(|_| SOCKET.to_string())
    }

    /// Whether the service took the last request; without it the screen
    /// stays on and the device keeps its idle timer.
    pub fn available(&self) -> bool {
        !self.unavailable
    }

    pub fn hold(&self) -> Hold {
        self.hold
    }

    #[cfg(unix)]
    fn send(&mut self, line: &str) -> bool {
        if self.stream.is_none() {
            match UnixStream::connect(Self::path()) {
                Ok(s) => {
                    let _ = s.set_nonblocking(true);
                    self.stream = Some(s);
                }
                Err(_) => {
                    self.unavailable = true;
                    return false;
                }
            }
        }
        let ok = self.stream.as_mut().is_some_and(|s| s.write_all(format!("{line}\n").as_bytes()).is_ok());
        if !ok {
            self.stream = None;
        }
        self.unavailable = !ok;
        ok
    }

    #[cfg(not(unix))]
    fn send(&mut self, _line: &str) -> bool {
        self.unavailable = true;
        false
    }

    /// Asks for `hold`, unless it is already held.
    pub fn set(&mut self, hold: Hold) {
        if hold == self.hold {
            return;
        }
        let line = match (self.hold, hold) {
            (_, Hold::None) => "release",
            (_, Hold::Awake) => "awake",
            (_, Hold::Lit) => "screen on",
            (_, Hold::ScreenOff) => "screen off",
        };
        if self.send(line) || hold == Hold::None {
            self.hold = hold;
        }
    }

    /// Puts the handheld to sleep now: through the service, or by asking
    /// gizlet-power directly as the Launcher's Sleep does.
    pub fn sleep_now(&mut self) {
        if !self.send("sleep") {
            #[cfg(target_os = "linux")]
            {
                let _ = std::process::Command::new("systemctl")
                    .args(["kill", "--kill-whom=main", "--signal=SIGUSR1", "gizlet-power.service"])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
            }
        }
    }

    /// Events since the last call.
    pub fn events(&mut self) -> Vec<PowerEvent> {
        #[cfg(unix)]
        if let Some(stream) = self.stream.as_mut() {
            let mut buf = [0u8; 256];
            loop {
                match stream.read(&mut buf) {
                    Ok(0) => {
                        self.stream = None;
                        self.hold = Hold::None;
                        break;
                    }
                    Ok(n) => self.pending.extend_from_slice(&buf[..n]),
                    Err(_) => break,
                }
            }
        }
        parse_events(&mut self.pending)
    }
}

/// Takes the complete lines out of `pending` and reads their events.
pub fn parse_events(pending: &mut Vec<u8>) -> Vec<PowerEvent> {
    let mut out = Vec::new();
    while let Some(end) = pending.iter().position(|&b| b == b'\n') {
        let line: Vec<u8> = pending.drain(..=end).collect();
        match String::from_utf8_lossy(&line).trim() {
            "power" => out.push(PowerEvent::PowerKey),
            "battery-low" => out.push(PowerEvent::BatteryLow),
            _ => {}
        }
    }
    out
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::BufRead;
    use std::os::unix::net::UnixListener;

    #[test]
    fn sends_hold_changes_and_reads_events() {
        let path = std::env::temp_dir().join(format!("my-pocket-core-power-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();
        std::env::set_var("GIZLET_POWER_SOCKET", &path);
        let mut power = Power::new();
        power.set(Hold::Awake);
        power.set(Hold::Awake);
        power.set(Hold::ScreenOff);
        power.set(Hold::Lit);
        power.set(Hold::Awake);
        power.set(Hold::None);
        let (mut conn, _) = listener.accept().unwrap();
        let reader = std::io::BufReader::new(conn.try_clone().unwrap());
        let lines: Vec<String> = reader.lines().take(5).map(Result::unwrap).collect();
        assert_eq!(lines, ["awake", "screen off", "screen on", "awake", "release"]);
        conn.write_all(b"power\nbattery-").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert_eq!(power.events(), [PowerEvent::PowerKey]);
        conn.write_all(b"low\n").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert_eq!(power.events(), [PowerEvent::BatteryLow]);
        drop(conn);
        std::fs::remove_file(&path).unwrap();

        std::env::set_var("GIZLET_POWER_SOCKET", "/nonexistent/my-pocket-core.sock");
        let mut none = Power::new();
        none.set(Hold::ScreenOff);
        assert!(!none.available());
        assert_eq!(none.hold(), Hold::None);
    }
}
