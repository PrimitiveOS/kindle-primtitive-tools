//! Sound for native PrimitiveOS apps: short effects and looping music.
//!
//! The Kindle has no speaker and no sound card. Its own player, `mplay`, plays a
//! WAV file through the stock audio manager, which sends it to the Bluetooth
//! headphones connected in Settings › Bluetooth (the path the Music app uses).
//! This crate plays WAV files that way, on a few independent channels
//! ("roads", as games call them): a looping music road and effect roads. A
//! sound on a road replaces the one before it; a loop starts again when it ends.
//!
//! - **Headphones.** Nothing plays while no Bluetooth audio device is connected,
//!   and a loop that was asked for starts once headphones connect.
//! - **Volume.** Each sound is scaled by the media volume (`/var/tmp/media/volume`,
//!   1 to 8), the level the Launcher's sound row and Music share.
//! - **No waiting.** Stopping a sound sends the player `TERM` and reaps it later,
//!   so the app's loop never blocks on the player.
//! - **Off the Kindle** (the desktop drivers and tests) nothing plays unless
//!   `PRIMITIVE_SOUND_PLAYER` names a program to run with the file's path.
//!
//! WAV files are 16-bit PCM (`afconvert -f WAVE -d LEI16@22050 -c 1` makes them
//! from MP3 on a Mac). Other WAV files play unscaled.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// The media volume shared with the Launcher and Music: 1 (quietest) to 8.
pub const VOLUME_FILE: &str = "/var/tmp/media/volume";
/// The Kindle's player.
pub const MPLAY: &str = "/usr/bin/mplay";
/// How long a connected-headphones answer is kept.
const HEADPHONES_FOR: Duration = Duration::from_secs(10);
/// How often a playing sound is checked (a loop restarts when its player ends).
pub const POLL: Duration = Duration::from_millis(500);
/// A stopped player that has not ended this long after `TERM` is killed.
const STOP_GRACE: Duration = Duration::from_secs(2);
/// A loop whose player ends sooner than this failed; it waits [`RETRY`] before trying again.
const FAILED_UNDER: Duration = Duration::from_secs(1);
const RETRY: Duration = Duration::from_secs(5);

#[derive(Debug, Default)]
struct Road {
    clip: Option<PathBuf>,
    looped: bool,
    child: Option<Child>,
    /// Which of the two scaled copies is next (the player may still read the other).
    flip: bool,
    /// When the player was started, and when a loop that failed may try again.
    started: Option<Instant>,
    retry_at: Option<Instant>,
}

/// The sound of one app.
pub struct Sound {
    player: Option<PathBuf>,
    dir: PathBuf,
    roads: Vec<Road>,
    /// Players sent `TERM`, with the time, reaped by `poll`.
    stopping: Vec<(Child, Instant)>,
    enabled: bool,
    headphones: Option<(bool, Instant)>,
    /// Overrides the headphones check (tests, and players that are not Bluetooth).
    always_audible: bool,
    volume_file: PathBuf,
}

impl Sound {
    /// Sound for app `name`: the Kindle's player when there is one, else
    /// `PRIMITIVE_SOUND_PLAYER`, else silence. Scratch files go to `/var/tmp/<name>-sound`.
    pub fn new(name: &str) -> Sound {
        let from_env = std::env::var_os("PRIMITIVE_SOUND_PLAYER").map(PathBuf::from);
        let (player, audible) = match from_env {
            Some(p) if p.as_os_str() == "none" => (None, false),
            Some(p) => (Some(p), true),
            None if Path::new(MPLAY).exists() => (Some(PathBuf::from(MPLAY)), false),
            None => (None, false),
        };
        let dir = if Path::new("/var/tmp").is_dir() {
            PathBuf::from(format!("/var/tmp/{name}-sound"))
        } else {
            std::env::temp_dir().join(format!("{name}-sound"))
        };
        let mut s = Sound::with_player(player, dir);
        s.always_audible = audible;
        s
    }

    /// Sound through `player` (run with a WAV file's path), with scratch files in `dir`.
    pub fn with_player(player: Option<PathBuf>, dir: PathBuf) -> Sound {
        Sound {
            player,
            dir,
            roads: (0..4).map(|_| Road::default()).collect(),
            stopping: Vec::new(),
            enabled: true,
            headphones: None,
            always_audible: true,
            volume_file: PathBuf::from(VOLUME_FILE),
        }
    }

    /// Use another volume file (tests).
    pub fn set_volume_file(&mut self, path: PathBuf) {
        self.volume_file = path;
    }

    /// Whether anything can play here at all.
    pub fn available(&self) -> bool {
        self.player.is_some()
    }

    /// Turn all sound on or off (a game's music setting, or the Kindle going to sleep).
    /// Off stops what plays; on starts the loops that were asked for again.
    pub fn set_enabled(&mut self, on: bool) {
        if self.enabled == on {
            return;
        }
        self.enabled = on;
        if on {
            for road in 0..self.roads.len() {
                if self.roads[road].looped {
                    self.launch(road);
                }
            }
        } else {
            for road in 0..self.roads.len() {
                self.halt(road);
            }
        }
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Play `clip` on `road`, replacing what plays there. Asking again for the
    /// loop that already plays on that road changes nothing.
    pub fn play(&mut self, road: usize, clip: &Path, looped: bool) {
        let Some(r) = self.roads.get(road) else { return };
        if looped && r.looped && r.clip.as_deref() == Some(clip) {
            return;
        }
        self.halt(road);
        let r = &mut self.roads[road];
        r.clip = Some(clip.to_path_buf());
        r.looped = looped;
        r.retry_at = None;
        self.launch(road);
    }

    /// Stop `road` and forget its sound.
    pub fn stop(&mut self, road: usize) {
        self.halt(road);
        if let Some(r) = self.roads.get_mut(road) {
            r.clip = None;
            r.looped = false;
        }
    }

    pub fn stop_all(&mut self) {
        for road in 0..self.roads.len() {
            self.stop(road);
        }
    }

    /// The sound asked for on `road` (playing, or waiting for headphones).
    pub fn wanted(&self, road: usize) -> Option<(&Path, bool)> {
        let r = self.roads.get(road)?;
        r.clip.as_deref().map(|c| (c, r.looped))
    }

    pub fn is_playing(&self, road: usize) -> bool {
        self.roads.get(road).is_some_and(|r| r.child.is_some())
    }

    /// Check the players: restart loops that ended, start loops that waited for
    /// headphones, reap stopped players. Returns when to call it next, while needed.
    pub fn poll(&mut self) -> Option<Instant> {
        let now = Instant::now();
        self.stopping.retain_mut(|(child, since)| match child.try_wait() {
            Ok(Some(_)) | Err(_) => false,
            Ok(None) if now.duration_since(*since) >= STOP_GRACE => {
                let _ = child.kill();
                let _ = child.wait();
                false
            }
            Ok(None) => true,
        });
        for road in 0..self.roads.len() {
            let ended = match self.roads[road].child.as_mut() {
                Some(child) => !matches!(child.try_wait(), Ok(None)),
                None => true,
            };
            if !ended {
                continue;
            }
            let was_running = self.roads[road].child.take().is_some();
            let quick = self.roads[road].started.is_some_and(|t| now.duration_since(t) < FAILED_UNDER);
            if self.roads[road].looped {
                if was_running && quick {
                    // the player could not play it: do not start it again at once
                    self.roads[road].retry_at = Some(now + RETRY);
                }
                if self.roads[road].retry_at.is_some_and(|t| now < t) {
                    continue;
                }
                self.roads[road].retry_at = None;
                self.launch(road);
            } else if self.roads[road].clip.is_some() && self.roads[road].child.is_none() {
                // a one-off sound that ended (or could not start) is done
                self.roads[road].clip = None;
            }
        }
        if !self.stopping.is_empty() || self.roads.iter().any(|r| r.child.is_some()) {
            return Some(now + POLL);
        }
        // a loop waiting for headphones: look again when the last answer expires
        let waiting = self.enabled && self.player.is_some() && self.roads.iter().any(|r| r.looped);
        waiting.then(|| now + HEADPHONES_FOR)
    }

    fn audible(&mut self) -> bool {
        if self.always_audible {
            return true;
        }
        let now = Instant::now();
        if let Some((yes, at)) = self.headphones {
            if now.duration_since(at) < HEADPHONES_FOR {
                return yes;
            }
        }
        let yes = headphones_connected();
        self.headphones = Some((yes, now));
        yes
    }

    fn level(&self) -> u8 {
        fs::read_to_string(&self.volume_file).ok().and_then(|t| t.trim().parse::<u8>().ok()).unwrap_or(8).clamp(1, 8)
    }

    fn launch(&mut self, road: usize) {
        if !self.enabled || self.roads[road].child.is_some() {
            return;
        }
        let (Some(player), Some(clip)) = (self.player.clone(), self.roads[road].clip.clone()) else { return };
        if !self.audible() {
            return;
        }
        let file = match self.scaled(road, &clip) {
            Some(f) => f,
            None => clip,
        };
        let mut command = Command::new(player);
        command.arg(&file).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        end_with_parent(&mut command);
        if let Ok(child) = command.spawn() {
            self.roads[road].child = Some(child);
            self.roads[road].started = Some(Instant::now());
        }
    }

    /// A copy of `clip` scaled to the media volume; `None` plays the file as it is.
    fn scaled(&mut self, road: usize, clip: &Path) -> Option<PathBuf> {
        let level = self.level();
        if level >= 8 {
            return None;
        }
        let bytes = fs::read(clip).ok()?;
        let scaled = scale_wav(&bytes, f32::from(level) / 8.0)?;
        fs::create_dir_all(&self.dir).ok()?;
        let r = &mut self.roads[road];
        r.flip = !r.flip;
        let path = self.dir.join(format!("road{road}-{}.wav", u8::from(r.flip)));
        fs::write(&path, scaled).ok()?;
        Some(path)
    }

    fn halt(&mut self, road: usize) {
        if let Some(child) = self.roads.get_mut(road).and_then(|r| r.child.take()) {
            terminate(&child);
            self.stopping.push((child, Instant::now()));
        }
    }
}

impl Drop for Sound {
    fn drop(&mut self) {
        for road in 0..self.roads.len() {
            self.halt(road);
        }
        for (mut child, _) in self.stopping.drain(..) {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// A 16-bit PCM WAV file with every sample scaled by `gain`; `None` for other files.
pub fn scale_wav(bytes: &[u8], gain: f32) -> Option<Vec<u8>> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return None;
    }
    let mut out = bytes.to_vec();
    let mut pos = 12;
    let mut pcm16 = false;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let len = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().ok()?) as usize;
        let body = pos + 8;
        let end = body.checked_add(len)?.min(bytes.len());
        if id == b"fmt " && len >= 16 {
            let format = u16::from_le_bytes(bytes[body..body + 2].try_into().ok()?);
            let bits = u16::from_le_bytes(bytes[body + 14..body + 16].try_into().ok()?);
            pcm16 = format == 1 && bits == 16;
        } else if id == b"data" {
            if !pcm16 {
                return None;
            }
            for i in (body..end - (end - body) % 2).step_by(2) {
                let s = i16::from_le_bytes([out[i], out[i + 1]]);
                let v = (f32::from(s) * gain).round().clamp(-32768.0, 32767.0) as i16;
                out[i..i + 2].copy_from_slice(&v.to_le_bytes());
            }
            return Some(out);
        }
        pos = body + len + (len % 2);
    }
    None
}

/// Whether the stock Bluetooth stack lists a connected device (`ListConnected`).
pub fn headphones_connected() -> bool {
    let Ok(output) = Command::new("lipc-hash-prop").args(["-n", "com.lab126.btfd", "ListConnected"]).output() else {
        return false;
    };
    connected_in(&String::from_utf8_lossy(&output.stdout))
}

/// Whether a `ListConnected` report has a connected device with a name.
pub fn connected_in(report: &str) -> bool {
    report.split("Hash Index").skip(1).any(|block| {
        let mut name = false;
        let mut connected = false;
        for line in block.lines() {
            if let Some((key, value)) = line.split_once('=') {
                let value = value.trim();
                match key.trim() {
                    "bd_name" => name = !value.trim_matches('"').is_empty(),
                    "is_connected" => connected = matches!(value, "(1)" | "1" | "yes"),
                    _ => {}
                }
            }
        }
        name && connected
    })
}

#[cfg(unix)]
fn terminate(child: &Child) {
    // SAFETY: kill only signals the player process this crate started.
    unsafe {
        libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
    }
}

#[cfg(not(unix))]
fn terminate(_child: &Child) {}

/// The player ends with the app, even when the app is killed.
#[cfg(target_os = "linux")]
fn end_with_parent(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: prctl in the forked child before exec, with no allocation.
    unsafe {
        command.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
}

#[cfg(not(target_os = "linux"))]
fn end_with_parent(_command: &mut Command) {}

#[cfg(test)]
mod tests {
    use super::*;

    fn wav(samples: &[i16]) -> Vec<u8> {
        let data = (samples.len() * 2) as u32;
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&8000u32.to_le_bytes());
        out.extend_from_slice(&16000u32.to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data.to_le_bytes());
        for s in samples {
            out.extend_from_slice(&s.to_le_bytes());
        }
        out
    }

    #[test]
    fn scaling_changes_only_the_samples() {
        let bytes = wav(&[1000, -1000, 32000]);
        let half = scale_wav(&bytes, 0.5).expect("pcm16");
        assert_eq!(&half[..44], &bytes[..44]);
        assert_eq!(&half[44..], &[500i16.to_le_bytes(), (-500i16).to_le_bytes(), 16000i16.to_le_bytes()].concat()[..]);
        assert_eq!(scale_wav(b"not a wav file", 0.5), None);
    }

    #[test]
    fn a_connected_device_is_found_in_the_report() {
        let report = "Hash Index 0\n bd_name = \"AirPods Pro\"\n is_connected = (1)\nHash Index 1\n bd_name = \"x\"\n is_connected = (0)\n";
        assert!(connected_in(report));
        assert!(!connected_in("Hash Index 0\n bd_name = \"x\"\n is_connected = (0)\n"));
        assert!(!connected_in(""));
    }

    /// A fake player that writes the file it was given to a log and plays for `secs`.
    fn fake_player(dir: &Path, secs: &str) -> PathBuf {
        let path = dir.join("player.sh");
        fs::write(&path, format!("#!/bin/sh\necho \"$1\" >> '{}/log'\nsleep {secs}\n", dir.display())).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        // another test's fork may still hold the new file open ("text file busy" on exec)
        std::thread::sleep(Duration::from_millis(150));
        path
    }

    fn log(dir: &Path) -> Vec<String> {
        fs::read_to_string(dir.join("log")).unwrap_or_default().lines().map(str::to_string).collect()
    }

    /// The log once it has `n` lines (a script can take a while to start from a slow disk).
    fn log_of(dir: &Path, n: usize) -> Vec<String> {
        let until = Instant::now() + Duration::from_secs(3);
        loop {
            let lines = log(dir);
            if lines.len() >= n || Instant::now() > until {
                return lines;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn a_loop_starts_again_and_a_new_sound_replaces_the_old() {
        let dir = std::env::temp_dir().join(format!("primitive-sound-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let clip = dir.join("theme.wav");
        fs::write(&clip, wav(&[100; 80])).unwrap();
        let other = dir.join("click.wav");
        fs::write(&other, wav(&[100; 8])).unwrap();
        let mut s = Sound::with_player(Some(fake_player(&dir, "1.2")), dir.join("scratch"));
        s.set_volume_file(dir.join("no-volume-file"));
        s.play(0, &clip, true);
        s.play(0, &clip, true); // the same loop: not restarted
        assert!(s.is_playing(0));
        log_of(&dir, 1);
        let until = Instant::now() + Duration::from_secs(5);
        while log(&dir).len() < 2 && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
            s.poll();
        }
        let lines = log(&dir);
        assert!(lines.len() >= 2, "the loop started again: {lines:?}");
        assert!(lines.iter().all(|l| l.ends_with("theme.wav")));
        s.play(3, &other, false);
        let until = Instant::now() + Duration::from_secs(3);
        while !log(&dir).iter().any(|l| l.ends_with("click.wav")) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(log(&dir).iter().any(|l| l.ends_with("click.wav")));
        let until = Instant::now() + Duration::from_secs(3);
        while s.wanted(3).is_some() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
            assert!(s.poll().is_some(), "the loop keeps the poll going");
        }
        assert_eq!(s.wanted(3), None, "a one-off sound is done when it ends");
        s.set_enabled(false);
        assert!(!s.is_playing(0));
        assert_eq!(s.wanted(0).map(|(_, l)| l), Some(true), "the loop is kept for later");
        s.stop_all();
        assert_eq!(s.wanted(0), None);
        drop(s);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_lower_volume_plays_a_scaled_copy() {
        let dir = std::env::temp_dir().join(format!("primitive-sound-volume-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let clip = dir.join("click.wav");
        fs::write(&clip, wav(&[8000; 8])).unwrap();
        fs::write(dir.join("volume"), "4\n").unwrap();
        let mut s = Sound::with_player(Some(fake_player(&dir, "0")), dir.join("scratch"));
        s.set_volume_file(dir.join("volume"));
        s.play(3, &clip, false);
        std::thread::sleep(Duration::from_millis(200));
        let played = PathBuf::from(log_of(&dir, 1).first().cloned().expect("played"));
        assert_ne!(played, clip, "a scaled copy is played");
        let bytes = fs::read(&played).unwrap();
        assert_eq!(i16::from_le_bytes([bytes[44], bytes[45]]), 4000);
        drop(s);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn without_a_player_nothing_happens() {
        let mut s = Sound::with_player(None, std::env::temp_dir().join("primitive-sound-none"));
        assert!(!s.available());
        s.play(0, Path::new("/nonexistent.wav"), true);
        assert!(!s.is_playing(0));
        assert_eq!(s.poll(), None, "nothing to wait for without a player");
    }
}

#[cfg(test)]
mod retry_tests {
    use super::*;

    #[test]
    fn a_loop_whose_player_fails_waits_before_trying_again() {
        let dir = std::env::temp_dir().join(format!("primitive-sound-retry-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let player = dir.join("fail.sh");
        fs::write(&player, format!("#!/bin/sh\necho \"$1\" >> '{}/log'\nexit 1\n", dir.display())).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&player, fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::thread::sleep(Duration::from_millis(150));
        let clip = dir.join("theme.wav");
        fs::write(&clip, b"RIFF").unwrap();
        let mut s = Sound::with_player(Some(player), dir.join("scratch"));
        s.set_volume_file(dir.join("no-volume"));
        s.play(0, &clip, true);
        let until = Instant::now() + Duration::from_millis(1500);
        while Instant::now() < until {
            std::thread::sleep(Duration::from_millis(50));
            s.poll();
        }
        let tries = fs::read_to_string(dir.join("log")).unwrap_or_default().lines().count();
        assert!(tries <= 2, "a failing player is not restarted on every poll: {tries} tries");
        drop(s);
        fs::remove_dir_all(&dir).unwrap();
    }
}
