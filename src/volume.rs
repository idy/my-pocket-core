//! The handheld's volume through ALSA's `amixer`, as the Launcher sets it:
//! equal steps in decibels along the control's upper range, leaving headroom
//! below its maximum. `amixer sset` runs on a background worker thread so
//! rapid volume taps never block the main render loop. Where there is no
//! `amixer` (macOS, Windows), the player's own volume is used instead.

#[cfg(target_os = "linux")]
use std::process::{Command, Stdio};
#[cfg(target_os = "linux")]
use std::sync::mpsc;

#[cfg(target_os = "linux")]
const PREFERRED: [&str; 6] = ["Master", "Playback", "PCM", "Speaker", "Headphone", "DAC"];
const HEADROOM_DB: f32 = 10.0;
const SPAN_DB: f32 = 40.0;
const MIN_SPAN_DB: f32 = 12.0;

#[cfg(target_os = "linux")]
fn amixer(args: &[&str]) -> Option<String> {
    let out = Command::new("amixer").args(args).stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The first `[NUMBER<suffix>` in amixer's output, such as `[70%]` or `[-28.69dB]`.
pub fn bracket(out: &str, suffix: &str) -> Option<f32> {
    out.split('[').find_map(|p| p.split_once(suffix).map(|(n, _)| n)).and_then(|n| n.parse().ok())
}

/// A control's decibel range from `amixer cget`.
pub fn db_range(out: &str) -> Option<(f32, f32)> {
    let field = |line: &str, key: &str| -> Option<f32> {
        let rest = &line[line.find(key)? + key.len()..];
        rest.split([',', ' ']).next()?.trim_end_matches("dB").parse().ok()
    };
    let db = out.lines().find(|l| l.contains("| dB"))?;
    let min = field(db, "-min=")?;
    if db.contains("dBscale-") {
        let raw = out.lines().find(|l| l.contains("type=INTEGER"))?;
        let steps = field(raw, ",max=")? - field(raw, ",min=")?;
        return Some((min, min + field(db, ",step=")? * steps));
    }
    Some((min, field(db, ",max=")?))
}

/// The decibels the level runs along: (top, span).
pub fn curve(min: f32, max: f32) -> Option<(f32, f32)> {
    let top = max - HEADROOM_DB;
    let span = SPAN_DB.min(top - min);
    (span >= MIN_SPAN_DB).then_some((top, span))
}

pub struct Volume {
    #[cfg(target_os = "linux")]
    control: Option<(String, Option<(f32, f32)>)>,
    #[cfg(target_os = "linux")]
    setter: Option<mpsc::Sender<(String, String)>>,
    /// The level, 0–1.
    level: f32,
}

impl Volume {
    pub fn detect() -> Volume {
        #[cfg(target_os = "linux")]
        {
            let control = amixer(&["scontrols"]).and_then(|list| {
                let names: Vec<String> = list.lines().filter_map(|l| l.split('\'').nth(1).map(String::from)).collect();
                let name =
                    PREFERRED.iter().find_map(|p| names.iter().find(|n| n.as_str() == *p)).or(names.first())?.clone();
                let curve = [format!("name={name} Playback Volume"), format!("name={name} Volume")]
                    .iter()
                    .find_map(|id| amixer(&["cget", id]).and_then(|out| db_range(&out)))
                    .and_then(|(min, max)| curve(min, max));
                Some((name, curve))
            });
            let setter = control.as_ref().map(|_| {
                let (tx, rx) = mpsc::channel::<(String, String)>();
                std::thread::spawn(move || {
                    while let Ok(mut pending) = rx.recv() {
                        // Coalesce rapid taps to the latest target level.
                        while let Ok(newer) = rx.try_recv() {
                            pending = newer;
                        }
                        let _ = amixer(&["-q", "--", "sset", &pending.0, &pending.1]);
                    }
                });
                tx
            });
            let mut v = Volume { control, setter, level: 0.8 };
            if let Some(level) = v.read() {
                v.level = level;
            }
            v
        }
        #[cfg(not(target_os = "linux"))]
        {
            Volume { level: 0.8 }
        }
    }

    /// Whether the system volume is set, rather than the player's.
    pub fn system(&self) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.control.is_some()
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }

    #[cfg(target_os = "linux")]
    fn read(&self) -> Option<f32> {
        let (name, curve) = self.control.as_ref()?;
        let out = amixer(&["sget", name])?;
        let pct = bracket(&out, "%]")?;
        match (curve, bracket(&out, "dB]")) {
            (Some(_), Some(_)) if pct == 0.0 => Some(0.0),
            (Some((top, span)), Some(db)) => Some((1.0 - (top - db) / span).clamp(0.0, 1.0)),
            _ => Some(pct / 100.0),
        }
    }

    pub fn level(&self) -> f32 {
        self.level
    }

    /// Changes the level by `step` and returns it.
    pub fn nudge(&mut self, step: f32) -> f32 {
        self.level = ((self.level + step) * 20.0).round().clamp(0.0, 20.0) / 20.0;
        #[cfg(target_os = "linux")]
        if let (Some((name, curve)), Some(setter)) = (&self.control, &self.setter) {
            let level = match curve {
                _ if self.level <= 0.0 => "0%".to_string(),
                Some((top, span)) => format!("{:.2}dB", top - span * (1.0 - self.level)),
                None => format!("{}%", (self.level * 100.0).round() as u32),
            };
            let _ = setter.send((name.clone(), level));
        }
        self.level
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_amixer() {
        let r36s = "numid=2,iface=MIXER,name='Master Playback Volume'\n  ; type=INTEGER,access=rw---R--,values=2,min=0,max=255,step=0\n  : values=178,178\n  | dBminmax-min=-95.00dB,max=0.00dB\n";
        assert_eq!(db_range(r36s), Some((-95.0, 0.0)));
        assert_eq!(curve(-95.0, 0.0), Some((-10.0, 40.0)));
        assert_eq!(curve(-10.0, 0.0), None);
        let scale = "  ; type=INTEGER,access=rw---R--,values=2,min=0,max=63,step=0\n  | dBscale-min=-63.00dB,step=1.00dB,mute=0\n";
        assert_eq!(db_range(scale), Some((-63.0, 0.0)));
        assert_eq!(bracket("  Front Left: Playback 178 [70%] [-28.69dB] [on]", "%]"), Some(70.0));
        assert_eq!(bracket("  Front Left: Playback 178 [70%] [-28.69dB] [on]", "dB]"), Some(-28.69));
    }
}
