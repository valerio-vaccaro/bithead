//! Announce new blocks with a chime and/or a spoken phrase.
//!
//! Announcements run on a background thread and never block sync. If several
//! blocks arrive while one is being announced, only the latest is spoken.
//! Audio is played with `pw-play` (PipeWire), `paplay` (PulseAudio), `aplay`
//! (ALSA) or `afplay` (macOS); without a player the terminal bell is used.
//! Speech uses, for the chosen language, the first available of: Piper (neural
//! voices, `BITHEAD_PIPER_VOICE`), `pico2wave`, `espeak-ng`/`espeak` (tuned for
//! clarity), `spd-say` or `say` (macOS).

use std::env;
use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::str::FromStr;
use std::sync::mpsc::{self, Sender};
use std::thread;

/// What to announce a new block with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Notify {
    Off,
    Sound,
    Speech,
    Both,
}

impl Notify {
    pub fn sound(self) -> bool {
        matches!(self, Notify::Sound | Notify::Both)
    }

    pub fn speech(self) -> bool {
        matches!(self, Notify::Speech | Notify::Both)
    }
}

impl FromStr for Notify {
    type Err = String;
    fn from_str(s: &str) -> Result<Notify, String> {
        match s.to_ascii_lowercase().as_str() {
            "off" | "none" => Ok(Notify::Off),
            "sound" => Ok(Notify::Sound),
            "speech" | "voice" => Ok(Notify::Speech),
            "both" | "all" => Ok(Notify::Both),
            other => Err(format!(
                "unknown notify mode '{}' (off, sound, speech, both)",
                other
            )),
        }
    }
}

/// A spoken language: its code, a display name, the TTS voice and the phrase.
/// `{h}` in the phrase is replaced with the block height.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Language {
    pub code: &'static str,
    pub name: &'static str,
    voice: &'static str,
    phrase: &'static str,
}

pub const LANGUAGES: &[Language] = &[
    Language {
        code: "en",
        name: "English",
        voice: "en",
        phrase: "New block at height {h}",
    },
    Language {
        code: "it",
        name: "Italiano",
        voice: "it",
        phrase: "Nuovo blocco all'altezza {h}",
    },
    Language {
        code: "es",
        name: "Español",
        voice: "es",
        phrase: "Nuevo bloque a la altura {h}",
    },
    Language {
        code: "fr",
        name: "Français",
        voice: "fr",
        phrase: "Nouveau bloc à la hauteur {h}",
    },
    Language {
        code: "de",
        name: "Deutsch",
        voice: "de",
        phrase: "Neuer Block auf Höhe {h}",
    },
    Language {
        code: "pt",
        name: "Português",
        voice: "pt",
        phrase: "Novo bloco na altura {h}",
    },
    Language {
        code: "ru",
        name: "Русский",
        voice: "ru",
        phrase: "Новый блок на высоте {h}",
    },
    Language {
        code: "zh",
        name: "中文",
        voice: "cmn",
        phrase: "新区块，高度 {h}",
    },
    Language {
        code: "ja",
        name: "日本語",
        voice: "ja",
        phrase: "新しいブロック、高さ {h}",
    },
    Language {
        code: "hu",
        name: "Magyar",
        voice: "hu",
        phrase: "Új blokk a(z) {h} magasságban",
    },
];

impl Language {
    pub fn by_code(code: &str) -> Option<&'static Language> {
        LANGUAGES.iter().find(|l| l.code.eq_ignore_ascii_case(code))
    }

    pub fn phrase(&self, height: u32) -> String {
        self.phrase.replace("{h}", &height.to_string())
    }
}

impl fmt::Display for Language {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.code)
    }
}

/// Sends announcements to a worker thread. `Announcer::default()` is silent.
#[derive(Clone, Default)]
pub struct Announcer {
    tx: Option<Sender<u32>>,
}

impl Announcer {
    /// Start a worker for `mode` in `lang`. Returns a silent announcer for `Notify::Off`.
    pub fn new(mode: Notify, lang: &'static Language) -> Announcer {
        if mode == Notify::Off {
            return Announcer::default();
        }
        let (tx, rx) = mpsc::channel::<u32>();
        let spawned = thread::Builder::new()
            .name("announce".into())
            .spawn(move || {
                while let Ok(mut height) = rx.recv() {
                    // Coalesce: if more blocks queued up, announce only the latest.
                    while let Ok(h) = rx.try_recv() {
                        height = h;
                    }
                    if mode.sound() {
                        play_chime();
                    }
                    if mode.speech() {
                        speak(lang, height);
                    }
                }
            });
        match spawned {
            Ok(_) => Announcer { tx: Some(tx) },
            Err(_) => Announcer::default(),
        }
    }

    /// Announce a block that extended the best chain. Never blocks.
    pub fn new_block(&self, height: u32) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(height);
        }
    }
}

/// Speech engines in order of preference. Piper (neural) and pico2wave sound
/// far more natural than espeak; they are used when available for the language.
const ENGINES: [&str; 7] = [
    "piper",
    "piper-tts",
    "pico2wave",
    "espeak-ng",
    "espeak",
    "spd-say",
    "say",
];

/// The speech engine that would be used, if any (for any language).
pub fn speech_engine() -> Option<&'static str> {
    ENGINES.into_iter().find(|e| find_exe(e))
}

/// Human-readable description of how `lang` will be spoken, e.g. for a log line.
pub fn describe_voice(lang: &Language) -> String {
    match voice_for(lang) {
        Some(Voice::Piper { model, .. }) => format!(
            "piper ({})",
            model.file_stem().unwrap_or_default().to_string_lossy()
        ),
        Some(Voice::Pico(l)) => format!("pico2wave ({})", l),
        Some(Voice::Espeak(e)) => format!("{} (voice {})", e, lang.voice),
        Some(Voice::SpeechDispatcher) => "speech-dispatcher".into(),
        Some(Voice::Say) => "say".into(),
        None => "none".into(),
    }
}

/// Whether a sound player is available (otherwise the terminal bell is used).
pub fn sound_player() -> Option<&'static str> {
    ["pw-play", "paplay", "aplay", "afplay"]
        .into_iter()
        .find(|e| find_exe(e))
}

enum Voice {
    Piper { exe: &'static str, model: PathBuf },
    Pico(&'static str),
    Espeak(&'static str),
    SpeechDispatcher,
    Say,
}

fn voice_for(lang: &Language) -> Option<Voice> {
    if let Some(exe) = ["piper", "piper-tts"].into_iter().find(|e| find_exe(e))
        && let Some(model) = piper_model(lang)
    {
        return Some(Voice::Piper { exe, model });
    }
    if find_exe("pico2wave")
        && let Some(l) = pico_lang(lang)
    {
        return Some(Voice::Pico(l));
    }
    if let Some(e) = ["espeak-ng", "espeak"].into_iter().find(|e| find_exe(e)) {
        return Some(Voice::Espeak(e));
    }
    if find_exe("spd-say") {
        return Some(Voice::SpeechDispatcher);
    }
    find_exe("say").then_some(Voice::Say)
}

fn pico_lang(lang: &Language) -> Option<&'static str> {
    Some(match lang.code {
        "en" => "en-US",
        "it" => "it-IT",
        "es" => "es-ES",
        "fr" => "fr-FR",
        "de" => "de-DE",
        _ => return None,
    })
}

/// Find a Piper voice (`<lang>_<REGION>-<name>-<quality>.onnx`) for `lang`.
/// `BITHEAD_PIPER_VOICE` may point to a model file, or to a directory to search;
/// otherwise the usual data directories are searched. Higher quality wins.
fn piper_model(lang: &Language) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(v) = env::var_os("BITHEAD_PIPER_VOICE") {
        let p = PathBuf::from(v);
        if p.is_file() {
            return Some(p);
        }
        dirs.push(p);
    }
    let data_home = env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|h| Path::new(&h).join(".local/share")));
    if let Some(d) = data_home {
        dirs.push(d.join("piper/voices"));
        dirs.push(d.join("piper"));
        dirs.push(d.join("piper-voices"));
    }
    dirs.extend(
        [
            "/usr/share/piper-voices",
            "/usr/share/piper/voices",
            "/usr/local/share/piper/voices",
        ]
        .map(PathBuf::from),
    );

    let prefix = format!("{}_", if lang.code == "zh" { "zh" } else { lang.code });
    let rank = |name: &str| {
        ["x_low", "low", "medium", "high"]
            .iter()
            .position(|q| name.ends_with(&format!("-{}.onnx", q)))
    };
    let mut best: Option<(Option<usize>, PathBuf)> = None;
    let mut stack = dirs;
    let mut visited = 0;
    while let Some(dir) = stack.pop() {
        visited += 1;
        if visited > 200 {
            break;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(&prefix) && name.ends_with(".onnx") {
                let r = rank(&name);
                if best.as_ref().is_none_or(|(br, bp)| (r, &path) > (*br, bp)) {
                    best = Some((r, path));
                }
            }
        }
    }
    best.map(|(_, p)| p)
}

fn find_exe(name: &str) -> bool {
    env::var_os("PATH")
        .map(|paths| env::split_paths(&paths).any(|dir| is_executable(&dir.join(name))))
        .unwrap_or(false)
}

fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// A per-process temporary WAV path.
fn temp_wav(tag: &str) -> PathBuf {
    env::temp_dir().join(format!("bithead-{}-{}.wav", std::process::id(), tag))
}

fn quiet(cmd: &mut Command) -> &mut Command {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
}

fn speak(lang: &Language, height: u32) {
    let phrase = lang.phrase(height);
    let wav = temp_wav("speech");
    let rendered = match voice_for(lang) {
        Some(Voice::Piper { exe, model }) => {
            // Piper reads the text on stdin; a slightly slower pace reads numbers better.
            let child = Command::new(exe)
                .arg("--model")
                .arg(&model)
                .args([
                    "--length_scale",
                    "1.1",
                    "--sentence_silence",
                    "0.2",
                    "--output_file",
                ])
                .arg(&wav)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
            child.is_ok_and(|mut c| {
                if let Some(mut stdin) = c.stdin.take() {
                    let _ = stdin.write_all(phrase.as_bytes());
                }
                c.wait().is_ok_and(|s| s.success())
            })
        }
        Some(Voice::Pico(l)) => quiet(
            Command::new("pico2wave")
                .args(["-l", l, "-w"])
                .arg(&wav)
                .arg(&phrase),
        )
        .status()
        .is_ok_and(|s| s.success()),
        Some(Voice::Espeak(e)) => {
            // Slower, slightly lower and with gaps between words: much easier to
            // follow than espeak's default rapid-fire delivery.
            quiet(
                Command::new(e)
                    .args(["-v", lang.voice, "-s", "145", "-p", "45", "-g", "3", "-w"])
                    .arg(&wav)
                    .arg(&phrase),
            )
            .status()
            .is_ok_and(|s| s.success())
        }
        Some(Voice::SpeechDispatcher) => {
            // -w waits until spoken, so announcements never overlap.
            let _ =
                quiet(Command::new("spd-say").args(["-w", "-r", "-15", "-l", lang.code, &phrase]))
                    .status();
            return;
        }
        Some(Voice::Say) => {
            let _ = quiet(Command::new("say").arg(&phrase)).status();
            return;
        }
        None => return,
    };
    if rendered {
        play_file(&wav);
    }
    let _ = std::fs::remove_file(&wav);
}

/// Play a WAV file with the best available player. Returns false if none worked.
fn play_file(path: &Path) -> bool {
    let Some(player) = sound_player() else {
        return false;
    };
    let mut cmd = Command::new(player);
    match player {
        "pw-play" => cmd.args(["--media-role", "Notification"]),
        "paplay" => cmd.arg("--property=media.role=event"),
        "aplay" => cmd.arg("-q"),
        _ => &mut cmd,
    };
    quiet(cmd.arg(path)).status().is_ok_and(|s| s.success())
}

fn play_chime() {
    let wav = temp_wav("chime");
    let played = std::fs::write(&wav, chime_wav()).is_ok() && play_file(&wav);
    let _ = std::fs::remove_file(&wav);
    if !played {
        let _ = std::io::stderr().write_all(b"\x07");
    }
}

/// A soft two-note bell chime (A5 then E6) as a 16-bit mono WAV file.
///
/// Each note is a sum of a few partials with their own decay, so it sounds
/// like a small bell instead of a bare sine beep; the notes overlap and ring
/// out, and the tail fades to silence to avoid clicks.
pub fn chime_wav() -> Vec<u8> {
    const RATE: u32 = 44_100;
    const LEN: f64 = 0.9;
    // (start s, frequency Hz, gain)
    let notes: [(f64, f64, f64); 2] = [(0.0, 880.0, 0.8), (0.13, 1318.5, 1.0)];
    // (frequency ratio, relative amplitude, decay per second)
    let partials: [(f64, f64, f64); 4] = [
        (1.0, 1.0, 4.5),
        (2.0, 0.35, 7.0),
        (3.0, 0.12, 10.0),
        (4.2, 0.06, 14.0),
    ];
    let n = (RATE as f64 * LEN) as usize;
    let mut buf = vec![0f64; n];
    for (start, freq, gain) in notes {
        let first = (start * RATE as f64) as usize;
        for (i, out) in buf.iter_mut().enumerate().skip(first) {
            let t = (i - first) as f64 / RATE as f64;
            let attack = (t / 0.004).min(1.0);
            let mut s = 0.0;
            for (ratio, amp, decay) in partials {
                s += (std::f64::consts::TAU * freq * ratio * t).sin() * amp * (-t * decay).exp();
            }
            *out += s * attack * gain;
        }
    }
    // Fade the last 80 ms, then normalize to a comfortable peak.
    let fade = (RATE as f64 * 0.08) as usize;
    for (k, s) in buf[n - fade..].iter_mut().enumerate() {
        *s *= 1.0 - k as f64 / fade as f64;
    }
    let peak = buf.iter().fold(0f64, |m, s| m.max(s.abs())).max(1e-9);
    let pcm: Vec<i16> = buf
        .iter()
        .map(|s| (s / peak * 0.45 * i16::MAX as f64) as i16)
        .collect();
    wav_bytes(RATE, &pcm)
}

fn wav_bytes(rate: u32, pcm: &[i16]) -> Vec<u8> {
    let data_len = (pcm.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for s in pcm {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_modes_and_languages() {
        assert_eq!("both".parse::<Notify>(), Ok(Notify::Both));
        assert_eq!("OFF".parse::<Notify>(), Ok(Notify::Off));
        assert!("loud".parse::<Notify>().is_err());
        assert_eq!(
            Language::by_code("IT").unwrap().phrase(42),
            "Nuovo blocco all'altezza 42"
        );
        assert!(Language::by_code("xx").is_none());
        for l in LANGUAGES {
            assert!(
                l.phrase(1).contains('1'),
                "{} phrase must contain the height",
                l.code
            );
        }
    }

    #[test]
    fn chime_is_valid_wav() {
        let w = chime_wav();
        assert_eq!(&w[0..4], b"RIFF");
        assert_eq!(&w[8..12], b"WAVE");
        assert_eq!(
            u32::from_le_bytes(w[40..44].try_into().unwrap()) as usize,
            w.len() - 44
        );
    }
}
