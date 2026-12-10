//! Disc images (`.iso`) of DVDs and Blu-rays, converted to MKV with FFmpeg.
//!
//! A movie or a series sometimes comes as an image of its disc. Media
//! servers play neither well, so the organizer remuxes the titles it wants
//! into Matroska: the video, audio and subtitle streams are copied as they
//! are (`-c copy`), without re-encoding, so nothing is lost. FFmpeg reads
//! the image directly, through libbluray for a Blu-ray and its `dvdvideo`
//! demuxer for a DVD; nothing is mounted.
//!
//! Copy-protected discs are refused, never decrypted: a Blu-ray with AACS or
//! BD+ fails to open, and a DVD whose video is scrambled with CSS is caught
//! by decoding its first seconds (FFmpeg would otherwise copy the scrambled
//! data into a file that does not play).
//!
//! Every audio track is kept as it is on the disc, and checked:
//!
//! - Tracks are mapped one by one from a probe of the title. On a Blu-ray,
//!   the playlist (`BDMV/PLAYLIST/*.mpls`, read with 7-Zip when it is
//!   installed) lists every audio track and its language; a track the probe
//!   did not find, or found without its parameters (it starts late), makes
//!   FFmpeg probe much further. If one is still missing or can't be stored,
//!   the title is not converted rather than converted without it.
//! - Matroska can't hold the LPCM framing of Blu-rays and DVDs, so LPCM is
//!   repacked as plain PCM of the same bit depth: the samples are
//!   identical. Every other audio format is copied bit for bit.
//! - The finished file is probed again, and must hold every track.
//!
//! The converted file is written straight into its destination folder under
//! a hidden temporary name (`.<name>.direkt-partial`), then renamed: a title
//! is written once, never copied again into a library on another
//! filesystem.
//!
//! Disc images are untrusted. FFmpeg only gets the image's own path, and
//! may only open local files.

use super::process::{self, Exit, Stop};
use regex::Regex;
use serde_json::Value;
use std::collections::HashMap;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

/// Most titles a DVD has (the DVD-Video limit).
const MAX_DVD_TITLES: u32 = 99;
/// Error output kept while reading a Blu-ray: it lists the playlists.
const PROBE_STDERR: usize = 1024 * 1024;
/// Shortest main title, in seconds (FFmpeg ignores shorter Blu-ray
/// playlists too).
const MIN_FEATURE: f64 = 180.0;
/// Shortest and longest title taken as an episode, in seconds.
const EPISODE_MIN: f64 = 10.0 * 60.0;
const EPISODE_MAX: f64 = 100.0 * 60.0;
/// How close a title must be to the sum of the shorter ones to be a
/// "play all" title: this share of its length, or this many seconds.
const PLAY_ALL_SHARE: f64 = 0.02;
const PLAY_ALL_SECONDS: f64 = 10.0;
/// Seconds of a DVD title decoded to check that it is not scrambled, and
/// the decoding errors in them that mean it is.
const CHECK_SECONDS: &str = "20";
const SCRAMBLED_ERRORS: usize = 25;
/// How far FFprobe reads to list titles: only their lengths are needed.
const LIST_PROBE: [&str; 4] = ["-probesize", "1000000", "-analyzeduration", "1"];
/// Standard output kept from a probe of a title's streams (JSON).
const MAX_PROBE_OUTPUT: usize = 1024 * 1024;
/// A conversion that stops before this share of the title is reported.
const MIN_CONVERTED_SHARE: f64 = 0.5;

/// How far FFmpeg reads into a title to find its streams and their
/// parameters. A track that only starts late in the title (a commentary, a
/// subtitle) may need the deep probe, which is only used when the normal
/// one missed something.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Depth {
    Normal,
    Deep,
}

impl Depth {
    fn args(self) -> [&'static str; 4] {
        match self {
            // 200 MB, 2 minutes.
            Self::Normal => ["-probesize", "200M", "-analyzeduration", "120000000"],
            // 4 GB, 15 minutes.
            Self::Deep => ["-probesize", "4G", "-analyzeduration", "900000000"],
        }
    }
}

/// What separates FFmpeg's lines.
const LINE_BREAKS: &[u8] = b"\n";

/// Whether `file_name` is a disc image Direkt converts: `.iso`.
pub fn is_disc_image(file_name: &str) -> bool {
    file_name
        .rsplit_once('.')
        .is_some_and(|(stem, ext)| !stem.is_empty() && ext.eq_ignore_ascii_case("iso"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    BluRay,
    Dvd,
}

impl Format {
    pub fn name(self) -> &'static str {
        match self {
            Self::BluRay => "Blu-ray",
            Self::Dvd => "DVD",
        }
    }
}

/// A title of a disc: a Blu-ray playlist or a DVD title.
#[derive(Debug, Clone, PartialEq)]
pub struct Title {
    /// The playlist (`00800.mpls`) or title number.
    pub number: u32,
    pub seconds: f64,
}

impl Title {
    /// `Playlist 00800`, `Title 03`: how converted titles are named.
    pub fn name(&self, format: Format) -> String {
        match format {
            Format::BluRay => format!("Playlist {:05}", self.number),
            Format::Dvd => format!("Title {:02}", self.number),
        }
    }
}

/// A disc's format and the titles worth converting, in disc order.
#[derive(Debug, Clone, PartialEq)]
pub struct Disc {
    pub format: Format,
    pub titles: Vec<Title>,
}

#[derive(Debug, thiserror::Error)]
pub enum DiscError {
    #[error("it is not {0} video disc")]
    NotVideo(&'static str),
    #[error("the disc is copy-protected ({0})")]
    Encrypted(&'static str),
    #[error("the disc has no title long enough to be a movie or an episode")]
    NoTitles,
    #[error("not every audio track could be kept: {0}")]
    Tracks(String),
    #[error("FFmpeg could not read the disc: {0}")]
    Unreadable(String),
    #[error("FFmpeg could not convert the title: {0}")]
    Failed(String),
    #[error("could not run FFmpeg: {0}")]
    Io(#[from] io::Error),
    #[error("interrupted")]
    Cancelled,
}

/// FFmpeg and FFprobe, and which discs they can read.
#[derive(Debug, Clone)]
pub struct Ffmpeg {
    ffmpeg: PathBuf,
    ffprobe: PathBuf,
    bluray: bool,
    dvd: bool,
}

impl Ffmpeg {
    /// Find `ffmpeg` and `ffprobe` on the `PATH`, and ask FFmpeg whether it
    /// was built with libbluray (`bluray` protocol) and the `dvdvideo`
    /// demuxer.
    pub async fn find() -> Option<Self> {
        let ffmpeg = process::find_program(&["ffmpeg"])?;
        let ffprobe = process::find_program(&["ffprobe"])?;
        let mut tool = Self::at(ffmpeg, ffprobe);
        tool.bluray = tool.lists("-protocols", "bluray").await;
        tool.dvd = tool.lists("-demuxers", "dvdvideo").await;
        Some(tool)
    }

    /// The given programs, assumed to read both kinds of disc.
    pub fn at(ffmpeg: impl Into<PathBuf>, ffprobe: impl Into<PathBuf>) -> Self {
        Self {
            ffmpeg: ffmpeg.into(),
            ffprobe: ffprobe.into(),
            bluray: true,
            dvd: true,
        }
    }

    pub fn program(&self) -> &Path {
        &self.ffmpeg
    }

    pub fn reads_bluray(&self) -> bool {
        self.bluray
    }

    pub fn reads_dvd(&self) -> bool {
        self.dvd
    }

    /// Whether `ffmpeg -<what>` lists `name`.
    async fn lists(&self, what: &str, name: &str) -> bool {
        let mut command = process::command(&self.ffmpeg);
        command.args(["-hide_banner", what]);
        let mut found = false;
        let cancel = CancellationToken::new();
        let run = process::run(command, &cancel, LINE_BREAKS, 4096, |line| {
            found |= line.split_whitespace().any(|word| word == name);
            Ok::<(), ()>(())
        });
        matches!(run.await, Ok(Exit { code: Some(0), .. })) && found
    }

    /// The format of the disc image `iso` and its titles.
    pub async fn read(&self, iso: &Path, cancel: &CancellationToken) -> Result<Disc, DiscError> {
        let kinds = match (self.bluray, self.dvd) {
            (true, true) => "a DVD or Blu-ray",
            (true, false) => "a Blu-ray (this FFmpeg cannot read DVDs)",
            (false, true) => "a DVD (this FFmpeg cannot read Blu-rays)",
            (false, false) => "a DVD or Blu-ray (this FFmpeg can read neither)",
        };
        if self.bluray {
            match self.bluray_titles(iso, cancel).await {
                Ok(titles) => {
                    return Ok(Disc {
                        format: Format::BluRay,
                        titles,
                    });
                }
                Err(DiscError::NotVideo(_)) => {}
                Err(e) => return Err(e),
            }
        }
        if self.dvd {
            return match self.dvd_titles(iso, cancel).await {
                Ok(titles) => Ok(Disc {
                    format: Format::Dvd,
                    titles,
                }),
                Err(DiscError::NotVideo(_)) => Err(DiscError::NotVideo(kinds)),
                Err(e) => Err(e),
            };
        }
        Err(DiscError::NotVideo(kinds))
    }

    /// The Blu-ray's playlists of three minutes or more, as libbluray lists
    /// them (without duplicates), from FFmpeg's log.
    async fn bluray_titles(
        &self,
        iso: &Path,
        cancel: &CancellationToken,
    ) -> Result<Vec<Title>, DiscError> {
        let mut command = process::command(&self.ffprobe);
        command
            .args(["-hide_banner", "-v", "info"])
            .args(["-protocol_whitelist", "file,bluray"])
            .args(LIST_PROBE)
            .args(["-show_entries", "format=duration", "-of", "csv=p=0", "-i"])
            .arg(bluray_url(iso));
        let exit = run(command, cancel, PROBE_STDERR, |_| Ok(())).await?;
        bluray_result(&exit)
    }

    /// The DVD's titles, probed one by one until the last.
    async fn dvd_titles(
        &self,
        iso: &Path,
        cancel: &CancellationToken,
    ) -> Result<Vec<Title>, DiscError> {
        let mut titles = Vec::new();
        for number in 1..=MAX_DVD_TITLES {
            let mut command = process::command(&self.ffprobe);
            command
                .args(["-hide_banner", "-v", "error", "-f", "dvdvideo"])
                .args(["-title", &number.to_string()])
                .args(LIST_PROBE)
                .args(["-show_entries", "format=duration", "-of", "csv=p=0", "-i"])
                .arg(iso);
            let mut duration = String::new();
            let exit = run(command, cancel, process::MAX_STDERR, |line| {
                if duration.is_empty() {
                    duration = line.trim().to_owned();
                }
                Ok(())
            })
            .await?;
            match dvd_title(number, &exit, &duration) {
                Probe::Found(title) => titles.push(title),
                Probe::Last => break,
                Probe::NotDvd if number == 1 => return Err(DiscError::NotVideo("a DVD")),
                Probe::NotDvd => break,
                Probe::Unusable(why) => {
                    tracing::debug!(title = number, %why, "DVD title skipped");
                }
            }
        }
        if titles.is_empty() {
            return Err(DiscError::NoTitles);
        }
        Ok(titles)
    }

    /// Fail with [`DiscError::Encrypted`] when the video of DVD title
    /// `number` is scrambled (CSS): decoding its first seconds then fails
    /// over and over.
    pub async fn check_dvd_title(
        &self,
        iso: &Path,
        number: u32,
        cancel: &CancellationToken,
    ) -> Result<(), DiscError> {
        let mut command = process::command(&self.ffmpeg);
        command
            .args(["-hide_banner", "-nostdin", "-v", "error", "-f", "dvdvideo"])
            .args(["-title", &number.to_string(), "-i"])
            .arg(iso)
            .args(["-map", "0:v:0", "-t", CHECK_SECONDS, "-f", "null", "-"]);
        let exit = run(command, cancel, process::MAX_STDERR, |_| Ok(())).await?;
        if decoding_errors(&exit.stderr) >= SCRAMBLED_ERRORS {
            return Err(DiscError::Encrypted("CSS"));
        }
        Ok(())
    }

    /// Probe the streams of `title` and decide how each is kept, probing
    /// deeper when a track was missed. `playlist` (Blu-ray) lists the audio
    /// tracks there must be, and their languages.
    pub async fn prepare(
        &self,
        iso: &Path,
        format: Format,
        title: &Title,
        playlist: Option<&Playlist>,
        cancel: &CancellationToken,
    ) -> Result<Prepared, DiscError> {
        let streams = self
            .probe_streams(iso, format, title, Depth::Normal, cancel)
            .await?;
        let prepared = |plan, depth| Prepared {
            iso: iso.to_path_buf(),
            format,
            title: title.clone(),
            plan,
            depth,
        };
        let why = match plan_streams(&streams, playlist) {
            Ok(plan) => return Ok(prepared(plan, Depth::Normal)),
            Err(PlanError::Unsupported(why)) => return Err(DiscError::Tracks(why)),
            Err(PlanError::Incomplete(why)) => why,
        };
        tracing::info!(title = title.number, %why, "probing the disc title further");
        let streams = self
            .probe_streams(iso, format, title, Depth::Deep, cancel)
            .await?;
        match plan_streams(&streams, playlist) {
            Ok(plan) => Ok(prepared(plan, Depth::Deep)),
            Err(PlanError::Incomplete(why) | PlanError::Unsupported(why)) => {
                Err(DiscError::Tracks(why))
            }
        }
    }

    async fn probe_streams(
        &self,
        iso: &Path,
        format: Format,
        title: &Title,
        depth: Depth,
        cancel: &CancellationToken,
    ) -> Result<Vec<Stream>, DiscError> {
        let mut command = process::command(&self.ffprobe);
        command.args(["-hide_banner", "-v", "error"]);
        input(&mut command, iso, format, title, depth);
        let exit_and_json = self.probe_json(command, cancel).await?;
        let (exit, json) = exit_and_json;
        if exit.code != Some(0) {
            return Err(DiscError::Unreadable(summary(&exit)));
        }
        parse_streams(&json)
            .ok_or_else(|| DiscError::Unreadable("FFprobe did not list the streams".into()))
    }

    /// Run a probe that prints streams as JSON on its standard output.
    async fn probe_json(
        &self,
        mut command: Command,
        cancel: &CancellationToken,
    ) -> Result<(Exit, String), DiscError> {
        command.args(["-show_entries", STREAM_ENTRIES, "-of", "json"]);
        let mut json = String::new();
        let exit = run(command, cancel, process::MAX_STDERR, |line| {
            if json.len() + line.len() > MAX_PROBE_OUTPUT {
                return Err(DiscError::Unreadable("FFprobe printed too much".into()));
            }
            json.push_str(line);
            json.push('\n');
            Ok(())
        })
        .await?;
        Ok((exit, json))
    }

    /// Write the title `prepared` into the Matroska file `out`, which must
    /// not exist, calling `on_percent` as it goes (0–100). Then check that
    /// `out` holds every track. `out` may be left behind on error.
    pub async fn remux(
        &self,
        prepared: &Prepared,
        out: &Path,
        cancel: &CancellationToken,
        mut on_percent: impl FnMut(u8),
    ) -> Result<(), DiscError> {
        let mut command = process::command(&self.ffmpeg);
        command.args(["-hide_banner", "-nostdin", "-v", "error"]);
        command.args(["-nostats", "-progress", "pipe:1"]);
        let title = &prepared.title;
        // A DVD's MPEG program stream gives some video frames no timestamp,
        // which Matroska refuses: FFmpeg fills them in (the data is not
        // touched).
        command.args(["-fflags", "+genpts"]);
        input(
            &mut command,
            &prepared.iso,
            prepared.format,
            title,
            prepared.depth,
        );
        command.args(output_args(&prepared.plan));
        // `bitexact` keeps the result the same from one run to the next (no
        // muxing date), so a title an earlier attempt placed is recognized.
        command
            .args(["-max_muxing_queue_size", "4096", "-fflags", "+bitexact"])
            .args(["-f", "matroska", "-n"])
            .arg(out);
        let total = title.seconds;
        let mut reached = 0.0_f64;
        let exit = run(command, cancel, process::MAX_STDERR, |line| {
            if let Some(seconds) = progress_seconds(line) {
                reached = reached.max(seconds);
                if total > 0.0 {
                    on_percent((reached / total * 100.0).clamp(0.0, 100.0) as u8);
                }
            }
            Ok(())
        })
        .await?;
        if exit.code != Some(0) {
            return Err(DiscError::Failed(summary(&exit)));
        }
        if reached > 0.0 && total > 0.0 && reached < total * MIN_CONVERTED_SHARE {
            return Err(DiscError::Failed(format!(
                "it stopped at {} of {}; the disc image may be damaged",
                clock(reached),
                clock(total)
            )));
        }
        let mut command = process::command(&self.ffprobe);
        command.args(["-hide_banner", "-v", "error", "-f", "matroska", "-i"]);
        command.arg(out);
        let (exit, json) = self.probe_json(command, cancel).await?;
        let written = (exit.code == Some(0))
            .then(|| parse_streams(&json))
            .flatten()
            .ok_or_else(|| DiscError::Failed("the converted file can't be read back".into()))?;
        check_written(&prepared.plan, &written).map_err(DiscError::Failed)
    }
}

/// The input options and input of a title.
fn input(command: &mut Command, iso: &Path, format: Format, title: &Title, depth: Depth) {
    let number = title.number.to_string();
    match format {
        Format::BluRay => command
            .args(["-protocol_whitelist", "file,bluray", "-playlist", &number])
            .args(depth.args())
            .arg("-i")
            .arg(bluray_url(iso)),
        Format::Dvd => command
            .args(["-f", "dvdvideo", "-title", &number])
            .args(depth.args())
            .arg("-i")
            .arg(iso),
    };
}

/// What probes list of each stream.
const STREAM_ENTRIES: &str = "stream=index,codec_type,codec_name,id,sample_fmt,bits_per_raw_sample,channels:stream_tags=language";

/// A stream of a title (or of a converted file), as FFprobe lists it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Stream {
    pub index: usize,
    pub kind: Kind,
    /// `none` when FFprobe could not tell.
    pub codec: String,
    /// The MPEG-TS PID on a Blu-ray (`0x1100`).
    pub pid: Option<u16>,
    pub sample_fmt: Option<String>,
    pub bits: Option<u32>,
    pub channels: u32,
    pub language: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Kind {
    Video,
    Audio,
    Subtitle,
    #[default]
    Other,
}

/// The streams in FFprobe's JSON output.
fn parse_streams(json: &str) -> Option<Vec<Stream>> {
    let value: Value = serde_json::from_str(json).ok()?;
    let streams = value.get("streams")?.as_array()?;
    let text = |s: &Value, key: &str| s.get(key).and_then(Value::as_str).map(str::to_owned);
    // Numbers come as numbers or as strings, depending on the field.
    let number = |s: &Value, key: &str| match s.get(key)? {
        Value::Number(n) => n.as_u64(),
        Value::String(t) => t.parse().ok(),
        _ => None,
    };
    streams
        .iter()
        .map(|s| {
            Some(Stream {
                index: usize::try_from(number(s, "index")?).ok()?,
                kind: match text(s, "codec_type").as_deref() {
                    Some("video") => Kind::Video,
                    Some("audio") => Kind::Audio,
                    Some("subtitle") => Kind::Subtitle,
                    _ => Kind::Other,
                },
                codec: text(s, "codec_name").unwrap_or_else(|| "none".into()),
                pid: text(s, "id")
                    .and_then(|id| u16::from_str_radix(id.strip_prefix("0x")?, 16).ok()),
                sample_fmt: text(s, "sample_fmt"),
                bits: number(s, "bits_per_raw_sample")
                    .and_then(|b| u32::try_from(b).ok())
                    .filter(|&b| b > 0),
                channels: number(s, "channels")
                    .and_then(|c| u32::try_from(c).ok())
                    .unwrap_or(0),
                language: s
                    .get("tags")
                    .and_then(|t| text(t, "language"))
                    .filter(|l| l != "und"),
            })
        })
        .collect()
}

/// Video formats of DVDs and Blu-rays, all of which Matroska holds.
const VIDEO_CODECS: &[&str] = &["mpeg1video", "mpeg2video", "h264", "hevc", "vc1"];
/// Audio formats copied bit for bit.
const COPIED_AUDIO: &[&str] = &[
    "ac3",
    "eac3",
    "truehd",
    "mlp",
    "dts",
    "mp1",
    "mp2",
    "mp3",
    "aac",
    "flac",
    "opus",
    "pcm_s16le",
    "pcm_s24le",
    "pcm_s32le",
    "pcm_s16be",
    "pcm_s24be",
    "pcm_s32be",
];
/// The LPCM of Blu-rays and DVDs, repacked as plain PCM.
const DISC_PCM: &[&str] = &["pcm_bluray", "pcm_dvd"];
/// Subtitle formats Matroska holds as they are.
const COPIED_SUBTITLES: &[&str] = &["hdmv_pgs_subtitle", "dvd_subtitle"];

/// How the streams of a title are written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub maps: Vec<Mapped>,
    /// Subtitle streams Matroska can't hold (Blu-ray text subtitles), left
    /// out.
    pub dropped: Vec<String>,
}

/// A stream of the title, written to the MKV.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mapped {
    pub input: usize,
    pub kind: Kind,
    pub codec: String,
    /// The PCM encoder LPCM is repacked with; copied otherwise.
    pub encoder: Option<&'static str>,
    /// Set on the MKV's track (Blu-ray languages come from the playlist).
    pub language: Option<String>,
}

impl Mapped {
    /// The format the track has in the MKV.
    fn written_codec(&self) -> &str {
        self.encoder.unwrap_or(&self.codec)
    }
}

/// A title ready to convert: which, how, and how far to probe.
#[derive(Debug, Clone, PartialEq)]
pub struct Prepared {
    iso: PathBuf,
    format: Format,
    pub title: Title,
    pub plan: Plan,
    depth: Depth,
}

#[derive(Debug, PartialEq, Eq)]
enum PlanError {
    /// A probe that reads further may find it.
    Incomplete(String),
    /// It can't be kept.
    Unsupported(String),
}

/// Decide how each stream is written. Every audio track must be known and
/// kept; so must the playlist's audio tracks, when it is given.
fn plan_streams(streams: &[Stream], playlist: Option<&Playlist>) -> Result<Plan, PlanError> {
    let languages: HashMap<u16, &str> = playlist
        .iter()
        .flat_map(|p| p.audio.iter().chain(&p.subtitles))
        .filter_map(|t| Some((t.pid, t.language.as_deref()?)))
        .collect();
    let mut maps = Vec::new();
    let mut dropped = Vec::new();
    for s in streams {
        let name = match s.pid {
            Some(pid) => format!("#{} ({pid:#06x}, {})", s.index, s.codec),
            None => format!("#{} ({})", s.index, s.codec),
        };
        let language = s
            .pid
            .and_then(|pid| languages.get(&pid))
            .map(|l| (*l).to_owned());
        let mapped = |encoder| Mapped {
            input: s.index,
            kind: s.kind,
            codec: s.codec.clone(),
            encoder,
            language: language.clone(),
        };
        match s.kind {
            Kind::Video if VIDEO_CODECS.contains(&s.codec.as_str()) => maps.push(mapped(None)),
            Kind::Video if s.codec == "none" => {
                return Err(PlanError::Incomplete(format!(
                    "video track {name} was not recognized"
                )));
            }
            Kind::Video => {
                return Err(PlanError::Unsupported(format!(
                    "video track {name} has a format Direkt does not convert"
                )));
            }
            Kind::Audio if s.codec == "none" || s.channels == 0 => {
                return Err(PlanError::Incomplete(format!(
                    "audio track {name} could not be read"
                )));
            }
            Kind::Audio if COPIED_AUDIO.contains(&s.codec.as_str()) => maps.push(mapped(None)),
            Kind::Audio if DISC_PCM.contains(&s.codec.as_str()) => {
                maps.push(mapped(Some(pcm_encoder(s))))
            }
            Kind::Audio => {
                return Err(PlanError::Unsupported(format!(
                    "audio track {name} has a format Matroska can't hold"
                )));
            }
            Kind::Subtitle if COPIED_SUBTITLES.contains(&s.codec.as_str()) => {
                maps.push(mapped(None))
            }
            Kind::Subtitle => dropped.push(name),
            Kind::Other => {}
        }
    }
    if !maps.iter().any(|m| m.kind == Kind::Video) {
        return Err(PlanError::Incomplete("no video track was found".into()));
    }
    if let Some(playlist) = playlist {
        let found: Vec<u16> = streams
            .iter()
            .filter(|s| s.kind == Kind::Audio)
            .filter_map(|s| s.pid)
            .collect();
        let missing: Vec<String> = playlist
            .audio
            .iter()
            .filter(|t| !found.contains(&t.pid))
            .map(|t| format!("{:#06x}", t.pid))
            .collect();
        if !missing.is_empty() {
            return Err(PlanError::Incomplete(format!(
                "the disc lists audio track(s) {} that were not found",
                missing.join(", ")
            )));
        }
    }
    Ok(Plan { maps, dropped })
}

/// PCM of the same bit depth: 16 bits, or 24 bits (which also holds a
/// DVD's 20), or 32.
fn pcm_encoder(s: &Stream) -> &'static str {
    let sixteen = s
        .sample_fmt
        .as_deref()
        .is_some_and(|f| f.starts_with("s16"));
    match s.bits {
        _ if sixteen => "pcm_s16le",
        Some(bits) if bits <= 16 => "pcm_s16le",
        Some(bits) if bits <= 24 => "pcm_s24le",
        _ => "pcm_s32le",
    }
}

/// The output options of a plan: each stream mapped in order, copied,
/// LPCM repacked, and the Blu-ray languages set.
fn output_args(plan: &Plan) -> Vec<String> {
    let mut args = Vec::new();
    for m in &plan.maps {
        args.extend(["-map".into(), format!("0:{}", m.input)]);
    }
    args.extend(["-c".into(), "copy".into()]);
    let (mut audio, mut subtitles) = (0, 0);
    for m in &plan.maps {
        let (letter, n) = match m.kind {
            Kind::Audio => {
                audio += 1;
                ("a", audio - 1)
            }
            Kind::Subtitle => {
                subtitles += 1;
                ("s", subtitles - 1)
            }
            _ => continue,
        };
        if let Some(encoder) = m.encoder {
            args.extend([format!("-c:{letter}:{n}"), encoder.into()]);
        }
        if let Some(language) = &m.language {
            args.extend([
                format!("-metadata:s:{letter}:{n}"),
                format!("language={language}"),
            ]);
        }
    }
    args
}

/// Whether the written file has every track the plan wrote, in order.
fn check_written(plan: &Plan, written: &[Stream]) -> Result<(), String> {
    let tracks = |kind: Kind| -> Vec<&str> {
        plan.maps
            .iter()
            .filter(|m| m.kind == kind)
            .map(Mapped::written_codec)
            .collect()
    };
    let found = |kind: Kind| -> Vec<&str> {
        written
            .iter()
            .filter(|s| s.kind == kind)
            .map(|s| s.codec.as_str())
            .collect()
    };
    for (kind, what) in [
        (Kind::Video, "video"),
        (Kind::Audio, "audio"),
        (Kind::Subtitle, "subtitle"),
    ] {
        let (expected, got) = (tracks(kind), found(kind));
        if expected != got {
            return Err(format!(
                "the converted file has {} {what} track(s) ({}) instead of {} ({})",
                got.len(),
                got.join(", "),
                expected.len(),
                expected.join(", ")
            ));
        }
    }
    Ok(())
}

/// The path of a Blu-ray playlist in the image: `BDMV/PLAYLIST/00800.mpls`.
pub fn playlist_path(number: u32) -> String {
    format!("BDMV/PLAYLIST/{number:05}.mpls")
}

/// What a Blu-ray playlist (`.mpls`) says about its title.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Playlist {
    /// The clips it plays (`00800` for `BDMV/STREAM/00800.m2ts`), once each.
    pub clips: Vec<String>,
    /// Its audio tracks (primary, then secondary), in the main clip.
    pub audio: Vec<Track>,
    /// Its graphic subtitles (PG).
    pub subtitles: Vec<Track>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Track {
    pub pid: u16,
    /// ISO 639-2, e.g. `eng`.
    pub language: Option<String>,
}

/// Read a playlist file. Its tracks come from the stream table of its first
/// play item. `None` when it is not a playlist; a table cut short gives the
/// tracks read so far.
pub fn parse_mpls(data: &[u8]) -> Option<Playlist> {
    let mut r = Reader::at(data, 0);
    if r.bytes(4)? != b"MPLS" {
        return None;
    }
    r.skip(4)?;
    let list_start = r.u32()? as usize;
    let mut r = Reader::at(data, list_start);
    r.skip(4 + 2)?; // length, reserved
    let items = r.u16()?;
    r.skip(2)?; // number of sub-paths
    let mut playlist = Playlist::default();
    let mut first_stn = None;
    for _ in 0..items {
        let length = r.u16()? as usize;
        let start = r.pos;
        let mut item = Reader::at(data, start);
        let clip = std::str::from_utf8(item.bytes(5)?).ok()?.to_owned();
        if !playlist.clips.contains(&clip) {
            playlist.clips.push(clip);
        }
        if first_stn.is_none() {
            item.skip(4)?; // codec identifier, "M2TS"
            let multi_angle = item.u16()? & 0x0010 != 0;
            item.skip(1 + 4 + 4 + 8 + 1 + 1 + 2)?;
            if multi_angle {
                let angles = item.u8()? as usize;
                item.skip(1 + angles.saturating_sub(1) * 10)?;
            }
            first_stn = Some(item.pos);
        }
        r = Reader::at(data, start.checked_add(length)?);
    }
    if let Some(stn) = first_stn {
        read_stn(data, stn, &mut playlist);
    }
    Some(playlist)
}

/// The audio and PG tracks of a stream table (STN_table), into `playlist`.
fn read_stn(data: &[u8], at: usize, playlist: &mut Playlist) -> Option<()> {
    let mut r = Reader::at(data, at);
    r.skip(2 + 2)?; // length, reserved
    let counts = r.bytes(7)?;
    let (video, audio, pg, ig, secondary_audio, pip_pg) = (
        counts[0], counts[1], counts[2], counts[3], counts[4], counts[6],
    );
    r.skip(5)?;
    for _ in 0..video {
        r.stream()?;
    }
    for _ in 0..audio {
        let (pid, language) = r.stream()?;
        if let Some(pid) = pid {
            playlist.audio.push(Track { pid, language });
        }
    }
    for _ in 0..u16::from(pg) + u16::from(pip_pg) {
        let (pid, language) = r.stream()?;
        if let Some(pid) = pid {
            playlist.subtitles.push(Track { pid, language });
        }
    }
    for _ in 0..ig {
        r.stream()?;
    }
    for _ in 0..secondary_audio {
        let (pid, language) = r.stream()?;
        if let Some(pid) = pid {
            playlist.audio.push(Track { pid, language });
        }
        // References to the primary audio tracks it mixes with, padded to
        // an even count.
        let refs = r.u8()? as usize;
        r.skip(1 + refs + refs % 2)?;
    }
    Some(())
}

/// Reads big-endian fields of a playlist, never past its end.
struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn at(data: &'a [u8], pos: usize) -> Self {
        Self { data, pos }
    }

    fn bytes(&mut self, n: usize) -> Option<&'a [u8]> {
        let bytes = self.data.get(self.pos..self.pos.checked_add(n)?)?;
        self.pos += n;
        Some(bytes)
    }

    fn skip(&mut self, n: usize) -> Option<()> {
        self.bytes(n).map(|_| ())
    }

    fn u8(&mut self) -> Option<u8> {
        Some(self.bytes(1)?[0])
    }

    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_be_bytes(self.bytes(2)?.try_into().ok()?))
    }

    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_be_bytes(self.bytes(4)?.try_into().ok()?))
    }

    /// A stream entry and its attributes: the PID, when the stream is in
    /// the main clip, and the language, when it has one.
    fn stream(&mut self) -> Option<(Option<u16>, Option<String>)> {
        let length = self.u8()? as usize;
        let mut entry = Reader::at(self.data, self.pos);
        let pid = match entry.u8()? {
            1 => entry.u16(),
            _ => None,
        };
        self.skip(length)?;
        let length = self.u8()? as usize;
        let mut attributes = Reader::at(self.data, self.pos);
        let language = match attributes.u8()? {
            // Audio: format and rate, then the language.
            0x03 | 0x04 | 0x80..=0x86 | 0xa1 | 0xa2 => {
                attributes.skip(1)?;
                attributes.bytes(3)
            }
            // Presentation and interactive graphics.
            0x90 | 0x91 => attributes.bytes(3),
            // Text subtitles: character code, then the language.
            0x92 => {
                attributes.skip(1)?;
                attributes.bytes(3)
            }
            _ => None,
        }
        .and_then(language_code);
        self.skip(length)?;
        Some((pid, language))
    }
}

/// An ISO 639-2 code: three ASCII letters.
fn language_code(bytes: &[u8]) -> Option<String> {
    (bytes.len() == 3 && bytes.iter().all(u8::is_ascii_alphabetic))
        .then(|| String::from_utf8_lossy(bytes).to_ascii_lowercase())
        .filter(|code| code != "und")
}

/// The size of the clips `playlist` plays, from a listing of the image
/// (`BDMV/STREAM/00800.m2ts`): about the size of the converted title.
pub fn clip_bytes<'a>(
    playlist: &Playlist,
    entries: impl IntoIterator<Item = (&'a str, u64)> + Clone,
) -> Option<u64> {
    playlist.clips.iter().try_fold(0u64, |sum, clip| {
        let name = format!("stream/{}.m2ts", clip.to_ascii_lowercase());
        let size = entries
            .clone()
            .into_iter()
            .find(|(path, _)| {
                path.to_ascii_lowercase()
                    .replace('\\', "/")
                    .ends_with(&name)
            })?
            .1;
        sum.checked_add(size)
    })
}

/// `bluray:/path/to/disc.iso`.
fn bluray_url(iso: &Path) -> OsString {
    let mut url = OsString::from("bluray:");
    url.push(iso);
    url
}

/// [`process::run`], with FFmpeg's errors.
async fn run(
    command: Command,
    cancel: &CancellationToken,
    max_stderr: usize,
    on_line: impl FnMut(&str) -> Result<(), DiscError>,
) -> Result<Exit, DiscError> {
    match process::run(command, cancel, LINE_BREAKS, max_stderr, on_line).await {
        Ok(exit) => Ok(exit),
        Err(Stop::Cancelled) => Err(DiscError::Cancelled),
        Err(Stop::Io(e)) => Err(DiscError::Io(e)),
        Err(Stop::Rejected(e)) => Err(e),
    }
}

/// `[bluray @ 0x…] playlist 00800.mpls (1:52:13)`.
static PLAYLIST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?m)\bplaylist (\d{1,5})\.mpls \((\d+):(\d{2}):(\d{2})\)").expect("valid regex")
});

/// The playlists of a Blu-ray from FFprobe's log, or why it can't be read.
fn bluray_result(exit: &Exit) -> Result<Vec<Title>, DiscError> {
    let log = &exit.stderr;
    if log.contains("encrypted with AACS") || log.contains("libaacs can't decrypt") {
        return Err(DiscError::Encrypted("AACS"));
    }
    if log.contains("BD+ encrypted") {
        return Err(DiscError::Encrypted("BD+"));
    }
    if log.contains("bd_open() failed") || log.contains("BluRay disc not detected") {
        return Err(DiscError::NotVideo("a Blu-ray"));
    }
    if log.contains(" 0 usable playlists") {
        return Err(DiscError::NoTitles);
    }
    let titles: Vec<Title> = PLAYLIST
        .captures_iter(log)
        .filter_map(|c| {
            let n = |i: usize| c[i].parse::<u32>().ok();
            Some(Title {
                number: n(1)?,
                seconds: f64::from(n(2)? * 3600 + n(3)? * 60 + n(4)?),
            })
        })
        .collect();
    if exit.code != Some(0) {
        return Err(DiscError::Unreadable(summary(exit)));
    }
    if titles.is_empty() {
        return Err(DiscError::Unreadable(
            "FFmpeg did not list the disc's playlists".into(),
        ));
    }
    Ok(titles)
}

/// What probing one DVD title found.
#[derive(Debug, PartialEq)]
enum Probe {
    Found(Title),
    /// There is no such title: the previous one was the last.
    Last,
    /// The image is not a DVD.
    NotDvd,
    /// The title exists but can't be used.
    Unusable(String),
}

fn dvd_title(number: u32, exit: &Exit, duration: &str) -> Probe {
    if exit.stderr.contains(&format!("Title {number} not found")) {
        return Probe::Last;
    }
    if exit.stderr.contains("Unable to open the VMG")
        || exit.stderr.contains("Unable to open the DVD")
    {
        return Probe::NotDvd;
    }
    if exit.code != Some(0) {
        return Probe::Unusable(summary(exit));
    }
    match duration.parse::<f64>() {
        Ok(seconds) if seconds.is_finite() && seconds > 0.0 => {
            Probe::Found(Title { number, seconds })
        }
        _ => Probe::Unusable(format!("no duration ({duration:?})")),
    }
}

/// The main feature: the longest title, if long enough. The first wins a
/// tie, as in FFmpeg.
pub fn main_title(titles: &[Title]) -> Option<&Title> {
    titles
        .iter()
        .filter(|t| t.seconds >= MIN_FEATURE)
        .fold(None, |best: Option<&Title>, t| match best {
            Some(b) if b.seconds >= t.seconds => Some(b),
            _ => Some(t),
        })
}

/// The titles that look like episodes: between 10 and 100 minutes, without
/// "play all" titles (as long as all the shorter ones together), in disc
/// order.
pub fn episode_titles(titles: &[Title]) -> Vec<&Title> {
    let candidates: Vec<&Title> = titles
        .iter()
        .filter(|t| (EPISODE_MIN..=EPISODE_MAX).contains(&t.seconds))
        .collect();
    candidates
        .iter()
        .filter(|t| {
            let shorter: Vec<f64> = candidates
                .iter()
                .filter(|o| o.seconds < t.seconds)
                .map(|o| o.seconds)
                .collect();
            let sum: f64 = shorter.iter().sum();
            let tolerance = (t.seconds * PLAY_ALL_SHARE).max(PLAY_ALL_SECONDS);
            !(shorter.len() >= 2 && (sum - t.seconds).abs() <= tolerance)
        })
        .copied()
        .collect()
}

/// The position FFmpeg's progress report gives, `out_time_us=…`, in
/// seconds.
fn progress_seconds(line: &str) -> Option<f64> {
    let micros: i64 = line.strip_prefix("out_time_us=")?.trim().parse().ok()?;
    (micros >= 0).then(|| micros as f64 / 1_000_000.0)
}

/// Lines of a video decoder's errors in FFmpeg's log
/// (`[mpeg2video @ 0x…] ac-tex damaged at 12 8`).
fn decoding_errors(log: &str) -> usize {
    log.lines()
        .filter(|l| l.starts_with("[mpeg") && l.contains("video @"))
        .count()
}

/// The last error lines of FFmpeg's output, without their `[demuxer @ 0x…]`
/// prefix.
fn summary(exit: &Exit) -> String {
    let lines: Vec<&str> = exit
        .stderr
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(
            |l| match l.strip_prefix('[').and_then(|r| r.split_once("] ")) {
                Some((_, rest)) => rest,
                None => l,
            },
        )
        .collect();
    let last = &lines[lines.len().saturating_sub(3)..];
    match (last.is_empty(), exit.code) {
        (false, _) => last.join("; "),
        (true, Some(code)) => format!("exit code {code}"),
        (true, None) => "it was stopped".into(),
    }
}

/// `1:52:13`.
fn clock(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn exit(code: i32, stderr: &str) -> Exit {
        Exit {
            code: Some(code),
            stderr: stderr.into(),
        }
    }

    fn title(number: u32, minutes: f64) -> Title {
        Title {
            number,
            seconds: minutes * 60.0,
        }
    }

    #[test]
    fn disc_images() {
        assert!(is_disc_image("Movie.2019.1080p.BluRay.iso"));
        assert!(is_disc_image("SHOW.S01.DISC1.ISO"));
        assert!(!is_disc_image(".iso"));
        assert!(!is_disc_image("Movie.2019.mkv"));
        assert!(!is_disc_image("Movie.iso.part1.rar"));
    }

    #[test]
    fn bluray_playlists_come_from_the_log() {
        let log = "\
[bluray @ 0x5581] 3 usable playlists:
[bluray @ 0x5581] playlist 00800.mpls (1:52:13)
[bluray @ 0x5581] playlist 00001.mpls (0:04:10)
[bluray @ 0x5581] playlist 00801.mpls (1:52:13)
[bluray @ 0x5581] selected 00800.mpls
";
        let titles = bluray_result(&exit(0, log)).unwrap();
        assert_eq!(
            titles,
            vec![
                Title {
                    number: 800,
                    seconds: 6733.0
                },
                Title {
                    number: 1,
                    seconds: 250.0
                },
                Title {
                    number: 801,
                    seconds: 6733.0
                },
            ]
        );
        assert_eq!(main_title(&titles).unwrap().number, 800, "first of a tie");
    }

    #[test]
    fn bluray_errors_are_classified() {
        let not_bd = "udfread ERROR: ECMA 167 Volume Recognition failed\n\
                      [bluray @ 0x59a9] bd_open() failed\n";
        assert!(matches!(
            bluray_result(&exit(1, not_bd)),
            Err(DiscError::NotVideo(_))
        ));
        assert!(matches!(
            bluray_result(&exit(1, "[bluray @ 0x1] BluRay disc not detected\n")),
            Err(DiscError::NotVideo(_))
        ));
        let aacs =
            "[bluray @ 0x1] Media stream encrypted with AACS, install and configure libaacs\n";
        assert!(matches!(
            bluray_result(&exit(1, aacs)),
            Err(DiscError::Encrypted("AACS"))
        ));
        assert!(matches!(
            bluray_result(&exit(
                1,
                "[bluray @ 0x1] Your libaacs can't decrypt this media\n"
            )),
            Err(DiscError::Encrypted("AACS"))
        ));
        assert!(matches!(
            bluray_result(&exit(
                1,
                "[bluray @ 0x1] Unable to decrypt BD+ encrypted media\n"
            )),
            Err(DiscError::Encrypted("BD+"))
        ));
        assert!(matches!(
            bluray_result(&exit(1, "[bluray @ 0x1] 0 usable playlists:\n")),
            Err(DiscError::NoTitles)
        ));
        match bluray_result(&exit(
            1,
            "[bluray @ 0x1] bd_select_playlist(00800.mpls) failed\n",
        )) {
            Err(DiscError::Unreadable(why)) => {
                assert_eq!(why, "bd_select_playlist(00800.mpls) failed")
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn dvd_titles_are_probed_until_the_last() {
        assert_eq!(
            dvd_title(3, &exit(0, ""), "2580.480000"),
            Probe::Found(Title {
                number: 3,
                seconds: 2580.48
            })
        );
        let missing = "[dvdvideo @ 0x1] Title 4 not found\n";
        assert_eq!(dvd_title(4, &exit(1, missing), ""), Probe::Last);
        let not_dvd = "[dvdvideo @ 0x6] libdvdread: DVDOpenFileUDF:UDFFindFile /VIDEO_TS/VIDEO_TS.IFO failed\n\
                       [dvdvideo @ 0x6] Unable to open the VMG (VIDEO_TS.IFO)\n";
        assert_eq!(dvd_title(1, &exit(1, not_dvd), ""), Probe::NotDvd);
        assert!(matches!(
            dvd_title(
                2,
                &exit(1, "[dvdvideo @ 0x1] Title 2 has invalid headers in VTS\n"),
                ""
            ),
            Probe::Unusable(_)
        ));
        assert!(matches!(
            dvd_title(2, &exit(0, ""), "N/A"),
            Probe::Unusable(_)
        ));
    }

    #[test]
    fn the_main_title_is_the_longest() {
        assert_eq!(main_title(&[]), None);
        assert_eq!(main_title(&[title(1, 2.0)]), None, "too short");
        let titles = [title(1, 0.5), title(2, 118.0), title(3, 12.0)];
        assert_eq!(main_title(&titles).unwrap().number, 2);
    }

    #[test]
    fn episodes_skip_extras_and_play_all() {
        // Four episodes, a "play all" title, a trailer and a long feature.
        let titles = [
            title(1, 88.1),
            title(2, 22.0),
            title(3, 21.5),
            title(4, 22.4),
            title(5, 22.2),
            title(6, 2.0),
            title(7, 140.0),
        ];
        let numbers: Vec<u32> = episode_titles(&titles).iter().map(|t| t.number).collect();
        assert_eq!(numbers, vec![2, 3, 4, 5]);
        // Episodes of uneven length are all kept.
        let titles = [title(1, 20.0), title(2, 22.0), title(3, 25.0)];
        assert_eq!(episode_titles(&titles).len(), 3);
        // Two hour-long episodes; no play-all.
        let titles = [title(1, 44.0), title(2, 45.0)];
        assert_eq!(episode_titles(&titles).len(), 2);
        // Two episodes and their play-all.
        let titles = [title(1, 44.0), title(2, 45.0), title(3, 89.0)];
        let numbers: Vec<u32> = episode_titles(&titles).iter().map(|t| t.number).collect();
        assert_eq!(numbers, vec![1, 2]);
    }

    #[test]
    fn progress_and_errors() {
        assert_eq!(progress_seconds("out_time_us=1500000"), Some(1.5));
        assert_eq!(progress_seconds("out_time_us=N/A"), None);
        assert_eq!(progress_seconds("out_time_us=-50"), None);
        assert_eq!(progress_seconds("progress=end"), None);
        let scrambled = "[mpeg2video @ 0x1] ac-tex damaged at 12 8\n".repeat(30)
            + "[dvdvideo @ 0x1] libdvdnav: some warning\n";
        assert_eq!(decoding_errors(&scrambled), 30);
        assert_eq!(decoding_errors("[dvdvideo @ 0x1] warning\n"), 0);
        assert_eq!(clock(6733.0), "1:52:13");
        assert_eq!(summary(&exit(1, "")), "exit code 1");
        assert_eq!(
            Title {
                number: 3,
                seconds: 1.0
            }
            .name(Format::Dvd),
            "Title 03"
        );
        assert_eq!(title(800, 1.0).name(Format::BluRay), "Playlist 00800");
    }

    fn stream(index: usize, kind: Kind, codec: &str, pid: u16) -> Stream {
        Stream {
            index,
            kind,
            codec: codec.into(),
            pid: Some(pid),
            channels: if kind == Kind::Audio { 6 } else { 0 },
            ..Default::default()
        }
    }

    fn track(pid: u16, language: &str) -> Track {
        Track {
            pid,
            language: Some(language.into()),
        }
    }

    #[test]
    fn streams_come_from_ffprobe_json() {
        let json = r#"{ "streams": [
            { "index": 0, "codec_name": "hevc", "codec_type": "video", "id": "0x1011" },
            { "index": 1, "codec_name": "truehd", "codec_type": "audio", "id": "0x1100",
              "sample_fmt": "s32", "channels": 8, "bits_per_raw_sample": "24" },
            { "index": 2, "codec_type": "audio", "id": "0x1101", "channels": 0 },
            { "index": 3, "codec_name": "dvd_subtitle", "codec_type": "subtitle", "id": "0x20",
              "tags": { "language": "fre" } },
            { "index": 4, "codec_name": "ac3", "codec_type": "audio", "channels": 2,
              "tags": { "language": "und" } }
        ] }"#;
        let streams = parse_streams(json).unwrap();
        assert_eq!(streams.len(), 5);
        assert_eq!(
            streams[1],
            Stream {
                index: 1,
                kind: Kind::Audio,
                codec: "truehd".into(),
                pid: Some(0x1100),
                sample_fmt: Some("s32".into()),
                bits: Some(24),
                channels: 8,
                language: None,
            }
        );
        assert_eq!(streams[2].codec, "none", "not recognized yet");
        assert_eq!(streams[3].language.as_deref(), Some("fre"));
        assert_eq!(streams[4].pid, None);
        assert_eq!(streams[4].language, None, "und is no language");
        assert_eq!(parse_streams("not json"), None);
    }

    #[test]
    fn every_audio_track_is_kept() {
        let mut pcm = stream(3, Kind::Audio, "pcm_bluray", 0x1102);
        pcm.sample_fmt = Some("s32".into());
        pcm.bits = Some(24);
        let streams = [
            stream(0, Kind::Video, "h264", 0x1011),
            stream(1, Kind::Audio, "dts", 0x1100),
            stream(2, Kind::Audio, "truehd", 0x1101),
            pcm,
            stream(4, Kind::Audio, "ac3", 0x1a00),
            stream(5, Kind::Subtitle, "hdmv_pgs_subtitle", 0x1200),
            stream(6, Kind::Subtitle, "hdmv_text_subtitle", 0x1800),
            stream(7, Kind::Other, "bin_data", 0x1300),
        ];
        let playlist = Playlist {
            clips: vec!["00800".into()],
            audio: vec![
                track(0x1100, "eng"),
                track(0x1101, "fre"),
                track(0x1102, "eng"),
                track(0x1a00, "eng"),
            ],
            subtitles: vec![track(0x1200, "fre")],
        };
        let plan = plan_streams(&streams, Some(&playlist)).unwrap();
        let mapped: Vec<(usize, Option<&str>, Option<&str>)> = plan
            .maps
            .iter()
            .map(|m| (m.input, m.encoder, m.language.as_deref()))
            .collect();
        assert_eq!(
            mapped,
            [
                (0, None, None),
                (1, None, Some("eng")),
                (2, None, Some("fre")),
                (3, Some("pcm_s24le"), Some("eng")),
                (4, None, Some("eng")),
                (5, None, Some("fre")),
            ]
        );
        assert_eq!(plan.dropped.len(), 1, "text subtitles: {:?}", plan.dropped);
        assert_eq!(
            output_args(&plan).join(" "),
            "-map 0:0 -map 0:1 -map 0:2 -map 0:3 -map 0:4 -map 0:5 -c copy \
             -metadata:s:a:0 language=eng -metadata:s:a:1 language=fre \
             -c:a:2 pcm_s24le -metadata:s:a:2 language=eng -metadata:s:a:3 language=eng \
             -metadata:s:s:0 language=fre"
        );

        // A track the disc lists but the probe did not find: probe further.
        let mut listed = playlist.clone();
        listed.audio.push(track(0x1103, "ger"));
        match plan_streams(&streams, Some(&listed)) {
            Err(PlanError::Incomplete(why)) => assert!(why.contains("0x1103"), "{why}"),
            other => panic!("{other:?}"),
        }
        // A track found without its parameters: probe further.
        let mut unknown = streams.to_vec();
        unknown[2].codec = "none".into();
        assert!(matches!(
            plan_streams(&unknown, None),
            Err(PlanError::Incomplete(_))
        ));
        // A format Matroska can't hold: never dropped silently.
        let mut odd = streams.to_vec();
        odd[4].codec = "wmav2".into();
        assert!(matches!(
            plan_streams(&odd, None),
            Err(PlanError::Unsupported(_))
        ));
        // No video.
        assert!(matches!(
            plan_streams(&streams[1..2], None),
            Err(PlanError::Incomplete(_))
        ));
    }

    #[test]
    fn lpcm_keeps_its_bit_depth() {
        let pcm = |fmt: &str, bits: Option<u32>| Stream {
            kind: Kind::Audio,
            codec: "pcm_bluray".into(),
            sample_fmt: Some(fmt.into()),
            bits,
            channels: 2,
            ..Default::default()
        };
        assert_eq!(pcm_encoder(&pcm("s16", Some(16))), "pcm_s16le");
        assert_eq!(pcm_encoder(&pcm("s16", None)), "pcm_s16le");
        assert_eq!(pcm_encoder(&pcm("s32", Some(20))), "pcm_s24le");
        assert_eq!(pcm_encoder(&pcm("s32", Some(24))), "pcm_s24le");
        assert_eq!(pcm_encoder(&pcm("s32", None)), "pcm_s32le", "never less");
    }

    #[test]
    fn the_written_file_must_hold_every_track() {
        let plan = plan_streams(
            &[
                stream(0, Kind::Video, "h264", 0x1011),
                stream(1, Kind::Audio, "dts", 0x1100),
                stream(2, Kind::Audio, "ac3", 0x1101),
            ],
            None,
        )
        .unwrap();
        let written = |codecs: &[(Kind, &str)]| -> Vec<Stream> {
            codecs
                .iter()
                .enumerate()
                .map(|(i, (kind, codec))| Stream {
                    index: i,
                    kind: *kind,
                    codec: (*codec).into(),
                    ..Default::default()
                })
                .collect()
        };
        let all = written(&[
            (Kind::Video, "h264"),
            (Kind::Audio, "dts"),
            (Kind::Audio, "ac3"),
        ]);
        check_written(&plan, &all).unwrap();
        let missing = written(&[(Kind::Video, "h264"), (Kind::Audio, "dts")]);
        let why = check_written(&plan, &missing).unwrap_err();
        assert!(
            why.contains("1 audio track(s) (dts) instead of 2 (dts, ac3)"),
            "{why}"
        );
    }

    /// A playlist file: one play item of clip `00800`, with a video, two
    /// audio tracks, a PG subtitle, and a secondary audio track.
    fn mpls() -> Vec<u8> {
        fn stream(pid: u16, coding: u8, language: &[u8]) -> Vec<u8> {
            let mut out = vec![9, 1];
            out.extend(pid.to_be_bytes());
            out.extend([0; 6]);
            let attributes: Vec<u8> = match coding {
                0x1b => vec![coding, 0x61],
                0x90 => [&[coding][..], language, &[0]].concat(),
                _ => [&[coding, 0x31][..], language].concat(),
            };
            out.push(attributes.len() as u8);
            out.extend(attributes);
            out
        }
        // Length, reserved, the counts (video, audio, PG, IG, secondary
        // audio, secondary video, PiP PG), reserved.
        let mut stn = vec![0, 0, 0, 0, 1, 2, 1, 0, 1, 0, 0, 0, 0, 0, 0, 0];
        stn.extend(stream(0x1011, 0x1b, b""));
        stn.extend(stream(0x1100, 0x83, b"eng"));
        stn.extend(stream(0x1101, 0x81, b"FRA"));
        stn.extend(stream(0x1200, 0x90, b"fre"));
        stn.extend(stream(0x1a00, 0xa1, b"eng"));
        stn.extend([1, 0, 0, 0]); // one primary audio reference, padded
        let stn_length = (stn.len() - 2) as u16;
        stn[..2].copy_from_slice(&stn_length.to_be_bytes());

        let mut item = b"00800M2TS".to_vec();
        item.extend([0, 0, 0]); // flags, STC id
        item.extend([0; 4 + 4 + 8 + 1 + 1 + 2]);
        item.extend(stn);
        let mut list = vec![0; 4];
        list.extend([0, 0, 0, 1, 0, 0]);
        list.extend((item.len() as u16).to_be_bytes());
        list.extend(item);
        let mut data = b"MPLS0200".to_vec();
        data.extend(40u32.to_be_bytes());
        data.resize(40, 0);
        data.extend(list);
        data
    }

    #[test]
    fn playlists_list_tracks_and_clips() {
        let playlist = parse_mpls(&mpls()).unwrap();
        assert_eq!(playlist.clips, ["00800"]);
        assert_eq!(
            playlist.audio,
            [
                track(0x1100, "eng"),
                track(0x1101, "fra"),
                track(0x1a00, "eng")
            ]
        );
        assert_eq!(playlist.subtitles, [track(0x1200, "fre")]);
        assert_eq!(playlist_path(800), "BDMV/PLAYLIST/00800.mpls");

        // Cut short, it keeps what was read; garbage is no playlist.
        let data = mpls();
        let cut = parse_mpls(&data[..data.len() - 30]).unwrap();
        assert_eq!(cut.audio.len(), 2);
        assert_eq!(parse_mpls(b"NOPE"), None);
        assert_eq!(parse_mpls(b"MPLS0200\xff\xff\xff\xff"), None);

        let entries = [
            ("BDMV/STREAM/00800.m2ts", 30_000u64),
            ("BDMV/STREAM/00801.m2ts", 5),
        ];
        assert_eq!(clip_bytes(&playlist, entries), Some(30_000));
        assert_eq!(clip_bytes(&playlist, [("other", 1u64)]), None);
    }

    /// FFmpeg for the tests that need a real one: on the `PATH`. Those
    /// tests are skipped without it.
    pub(crate) async fn real() -> Option<Ffmpeg> {
        Ffmpeg::find().await
    }

    /// With a real FFmpeg: a file that is no disc is recognized as such.
    #[tokio::test]
    async fn real_ffmpeg_refuses_what_is_no_disc() {
        let Some(ffmpeg) = real().await else {
            eprintln!("FFmpeg not found; skipping");
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let iso = dir.path().join("not a disc.iso");
        let junk: Vec<u8> = (0..2_000_000u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
            .collect();
        std::fs::write(&iso, junk).unwrap();
        let result = ffmpeg.read(&iso, &CancellationToken::new()).await;
        assert!(matches!(result, Err(DiscError::NotVideo(_))), "{result:?}");
    }

    /// Opt-in, with a real FFmpeg and a real disc image named by
    /// `DIREKT_TEST_ISO`: its titles are read and the main one converted
    /// (into a temporary folder; it needs room for the title).
    #[tokio::test]
    async fn real_disc_image_is_converted() {
        let Some(iso) = std::env::var_os("DIREKT_TEST_ISO").map(PathBuf::from) else {
            return;
        };
        let ffmpeg = real().await.expect("FFmpeg on the PATH");
        let cancel = CancellationToken::new();
        let disc = ffmpeg.read(&iso, &cancel).await.unwrap();
        eprintln!("{disc:?}");
        let main = main_title(&disc.titles).expect("a main title").clone();
        if disc.format == Format::Dvd {
            ffmpeg
                .check_dvd_title(&iso, main.number, &cancel)
                .await
                .unwrap();
        }
        let prepared = ffmpeg
            .prepare(&iso, disc.format, &main, None, &cancel)
            .await
            .unwrap();
        eprintln!("{:?}", prepared.plan);
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("main.mkv");
        let mut last = 0;
        ffmpeg
            .remux(&prepared, &out, &cancel, |p| last = p)
            .await
            .unwrap();
        assert!(last >= 90, "progress reached {last}%");
        assert!(std::fs::metadata(&out).unwrap().len() > 0);
    }
}
