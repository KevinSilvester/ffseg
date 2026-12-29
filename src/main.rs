use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::str::FromStr;
use std::sync::mpsc;

use anyhow::{Context, anyhow, bail};
use clap::Parser;
use clap::builder::styling::{Color, Effects, RgbColor, Style};
use indicatif::{HumanBytes, HumanDuration, MultiProgress, ProgressBar, ProgressStyle};
use path_absolutize::*;
use serde::{Deserialize, Deserializer, Serialize};

const DEFAULT_FFMPEG: &str = "ffmpeg";
const DEFAULT_FFPROBE: &str = "ffprobe";
const DEFAULT_SEGMENT_LENGTH: usize = 120; // seconds
// const DEFAULT_CONCURRENT_JOBS: usize = 2;
// const DEFAULT_OUTPUT_CONTAINER: &str = "mkv";

const MAX_ATTEMPTS: i32 = 5;

const RED: Style = Style::new()
    .fg_color(Some(Color::Rgb(RgbColor(235, 66, 66))))
    .effects(Effects::BOLD);
const GREY: Style = Style::new()
    .fg_color(Some(Color::Rgb(RgbColor(112, 112, 112))))
    .effects(Effects::BOLD);
const BLUE: Style = Style::new()
    .fg_color(Some(Color::Rgb(RgbColor(2, 149, 235))))
    .effects(Effects::BOLD);
const GREEN: Style = Style::new()
    .fg_color(Some(Color::Rgb(RgbColor(57, 219, 57))))
    .effects(Effects::BOLD);
const AMBER: Style = Style::new()
    .fg_color(Some(Color::Rgb(RgbColor(245, 181, 61))))
    .effects(Effects::BOLD);
const WHITE: Style = Style::new()
    .fg_color(Some(Color::Rgb(RgbColor(255, 255, 255))))
    .effects(Effects::BOLD);

#[macro_export]
macro_rules! c_println {
    (red, $($arg:tt)*) =>   {{ eprintln!("{0}{1}{0:#}",RED, format_args!($($arg)*)) }};
    (blue, $($arg:tt)*) =>  {{ println!("{0}{1}{0:#}",BLUE, format_args!($($arg)*)) }};
}

fn config_path() -> PathBuf {
    dirs::home_dir()
        .expect("HOME NOT FOUND 😱")
        .join(".config")
        .join("ffseg.yml")
}

#[derive(Parser, Clone, Debug)]
#[command(version, about)]
pub struct Args {
    /// Input file.
    #[arg(short, long, required = true)]
    input: PathBuf,

    /// Path to config file
    #[arg(long, default_value_os_t = config_path())]
    config: PathBuf,

    /// Profile name
    #[arg(short, long)]
    profile: Option<String>,

    /// Path to ffmpeg binary
    #[arg(long)]
    ffmpeg: Option<String>,

    /// Path to ffprobe binary
    #[arg(long)]
    ffprobe: Option<String>,

    /// Segment length of transcoded parts in seconds.
    #[arg(short, long)]
    segment_length: Option<usize>,

    /// Print the transcode setting and jobs in json format
    #[arg(long, default_value_t = false)]
    dry_run: bool,

    /// Output file.
    #[arg(short, long)]
    output: Option<String>,

    /// Resume a transcode with previous settings
    #[arg(long, conflicts_with_all = ["profile", "ffmpeg" , "ffprobe", "segment_length", "dry_run", "output"], default_value_t = false)]
    resume: bool,
}

#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct Config {
    ffmpeg: String,
    ffprobe: String,
    profiles: HashMap<String, Profile>,
}

impl Default for Config {
    fn default() -> Config {
        Config {
            ffmpeg: DEFAULT_FFMPEG.into(),
            ffprobe: DEFAULT_FFPROBE.into(),
            profiles: HashMap::new(),
        }
    }
}

// TODO: make field for attachments
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
struct Profile {
    segment_length: usize,
    // concurrent_jobs: usize,
    audio: Option<ProfileStream>,
    video: Option<ProfileStream>,
    subtitles: Option<ProfileStream>,
    copy_cover: bool,
    copy_attachments: bool,
    output: String,
    input_args: Vec<String>,
    output_args: Vec<String>,
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            segment_length: DEFAULT_SEGMENT_LENGTH,
            // concurrent_jobs: DEFAULT_CONCURRENT_JOBS,
            audio: None,
            video: None,
            subtitles: None,
            copy_cover: true,
            copy_attachments: true,
            output: "{input.name}-transcode.mkv".into(),
            input_args: vec![],
            output_args: vec![],
        }
    }
}

bitflags::bitflags! {
    #[derive(Serialize, Deserialize, Default,Clone, Debug, PartialEq, Eq)]
    #[serde(transparent)]
    pub struct StreamDisposition: u8 {
        #[bitflags(flag_name = "default")]
        const DEFAULT = 1 << Self::DEFAULT_SHIFT;

        #[bitflags(flag_name = "attached_pic")]
        const ATTACHED_PIC = 1 << Self::ATTACHED_PIC_SHIFT;

        #[bitflags(flag_name = "dub")]
        const DUB = 1 << Self::DUB_SHIFT;

        #[bitflags(flag_name = "forced")]
        const FORCED = 1 << Self::FORCED_SHIFT;
    }
}

impl StreamDisposition {
    const DEFAULT_SHIFT: u8 = 0;
    const ATTACHED_PIC_SHIFT: u8 = 1;
    const DUB_SHIFT: u8 = 2;
    const FORCED_SHIFT: u8 = 3;

    fn from_ffprobe(val: &MediaInfoStreamsDisp) -> Self {
        let mut bits = 0;
        bits |= val.default << Self::DEFAULT_SHIFT;
        bits |= val.attached_pic << Self::ATTACHED_PIC_SHIFT;
        bits |= val.dub << Self::DUB_SHIFT;
        bits |= val.forced << Self::FORCED_SHIFT;
        Self::from_bits_retain(bits)
    }
}

fn deserialize_string_or_vec<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    match StringOrValue::<Vec<String>>::deserialize(deserializer)? {
        StringOrValue::String(s) => Ok(vec![s]),
        StringOrValue::Value(value) => Ok(value),
    }
}

#[derive(Debug, Serialize, Clone, Deserialize)]
struct ProfileStream {
    codec: String,
    #[serde(default, deserialize_with = "deserialize_string_or_vec")]
    options: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_string_or_vec")]
    filters: Vec<String>,
    #[serde(default)]
    formats: Vec<String>,
    #[serde(default)]
    languages: Vec<String>,
    #[serde(default)]
    disposition: StreamDisposition,
}

#[derive(Debug, Serialize, Deserialize)]
struct TranscodeSettings {
    ffmpeg: String,
    ffprobe: String,
    segment_length: usize,
    // concurrent_jobs: usize,
    audio: Option<ProfileStream>,
    video: Option<ProfileStream>,
    subtitles: Option<ProfileStream>,
    copy_cover: bool,
    copy_attachments: bool,
    output: String,
    input_args: Vec<String>,
    output_args: Vec<String>,
}

impl TranscodeSettings {
    pub fn new(ffmpeg: String, ffprobe: String, profile: Profile) -> TranscodeSettings {
        Self {
            ffmpeg,
            ffprobe,
            segment_length: profile.segment_length,
            // concurrent_jobs: profile.concurrent_jobs,
            audio: profile.audio,
            video: profile.video,
            subtitles: profile.subtitles,
            copy_cover: profile.copy_cover,
            copy_attachments: profile.copy_attachments,
            output: profile.output,
            input_args: profile.input_args,
            output_args: profile.output_args,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
enum TranscodeJob {
    Cover {
        stream: usize,
        ffmpeg_args: String,
        output: String,
        status: TranscodeJobStatus,
    },
    Audio {
        streams: Vec<usize>,
        ffmpeg_args: String,
        output: String,
        status: TranscodeJobStatus,
    },
    Video {
        index: usize,
        ts_start: String,
        ffmpeg_args: String,
        output: String,
        status: TranscodeJobStatus,
    },
    Concat {
        ffmpeg_args: String,
        output: String,
        status: TranscodeJobStatus,
    },
    Mux {
        ffmpeg_args: String,
        output: String,
        status: TranscodeJobStatus,
    },
}

impl std::fmt::Display for TranscodeJob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TranscodeJob::Mux { .. } => write!(f, "MUX"),
            TranscodeJob::Audio { .. } => write!(f, "AUDIO"),
            TranscodeJob::Concat { .. } => write!(f, "CONCAT"),
            TranscodeJob::Cover { .. } => write!(f, "COVER"),
            TranscodeJob::Video { index, .. } => write!(f, "VIDEO - #{index}"),
        }
    }
}

impl TranscodeJob {
    pub fn set_status(&mut self, status_new: TranscodeJobStatus) {
        match *self {
            TranscodeJob::Mux { ref mut status, .. }
            | TranscodeJob::Audio { ref mut status, .. }
            | TranscodeJob::Concat { ref mut status, .. }
            | TranscodeJob::Cover { ref mut status, .. }
            | TranscodeJob::Video { ref mut status, .. } => *status = status_new,
        }
    }

    pub fn status(&self) -> &TranscodeJobStatus {
        match *self {
            TranscodeJob::Mux { ref status, .. }
            | TranscodeJob::Audio { ref status, .. }
            | TranscodeJob::Concat { ref status, .. }
            | TranscodeJob::Cover { ref status, .. }
            | TranscodeJob::Video { ref status, .. } => status,
        }
    }

    pub fn output(&self) -> &str {
        match *self {
            TranscodeJob::Mux { ref output, .. }
            | TranscodeJob::Audio { ref output, .. }
            | TranscodeJob::Concat { ref output, .. }
            | TranscodeJob::Cover { ref output, .. }
            | TranscodeJob::Video { ref output, .. } => output,
        }
    }

    pub fn ffmpeg_args(&self) -> &str {
        match *self {
            TranscodeJob::Mux {
                ref ffmpeg_args, ..
            }
            | TranscodeJob::Audio {
                ref ffmpeg_args, ..
            }
            | TranscodeJob::Concat {
                ref ffmpeg_args, ..
            }
            | TranscodeJob::Cover {
                ref ffmpeg_args, ..
            }
            | TranscodeJob::Video {
                ref ffmpeg_args, ..
            } => ffmpeg_args,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
enum TranscodeJobStatus {
    Done,
    Pending,
    Error,
}

fn load_config(path: &Path) -> anyhow::Result<Config> {
    if !std::fs::exists(path)? {
        bail!("fuck off and make a config file")
    }

    let config_str = std::fs::read_to_string(path)?;
    Ok(serde_saphyr::from_slice(config_str.as_bytes())?)
}

#[derive(Deserialize)]
#[serde(untagged)]
enum StringOrValue<T> {
    String(String),
    Value(T),
}

fn deserialize_string_or_number<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: FromStr + Deserialize<'de>,
    T::Err: std::fmt::Display,
{
    match StringOrValue::<T>::deserialize(deserializer)? {
        StringOrValue::String(s) => s.parse().map_err(serde::de::Error::custom),
        StringOrValue::Value(value) => Ok(value),
    }
}

fn deserialize_frame_rate<'de, D>(deserializer: D) -> Result<f32, D::Error>
where
    D: Deserializer<'de>,
{
    match StringOrValue::<f32>::deserialize(deserializer)? {
        StringOrValue::String(value) => {
            let (num, den) = match value.split_once('/') {
                Some(val) => val,
                None => {
                    return Err(serde::de::Error::custom(
                        "Exptected frame_rate in format num/num",
                    ));
                }
            };
            let num: f32 = num.parse().map_err(serde::de::Error::custom)?;
            let den: f32 = den.parse().map_err(serde::de::Error::custom)?;
            if den == 0.0 {
                return Ok(den);
            }

            Ok(num / den)
        }
        StringOrValue::Value(n) => Ok(n),
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct MediaInfo {
    format: MediaInfoFormat,
    streams: Vec<MediaInfoStreams>,
}

#[derive(Debug, Serialize, Deserialize)]
struct MediaInfoStreams {
    index: usize,
    codec_name: String,
    codec_type: String,
    #[serde(deserialize_with = "deserialize_frame_rate")]
    r_frame_rate: f32,
    #[serde(deserialize_with = "deserialize_frame_rate")]
    avg_frame_rate: f32,
    // #[serde(deserialize_with = "deserialize_disposition")]
    // disposition: StreamDisposition,
    disposition: MediaInfoStreamsDisp,
    #[serde(default)]
    tags: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct MediaInfoStreamsDisp {
    default: u8,
    attached_pic: u8,
    dub: u8,
    forced: u8,
}

#[derive(Debug, Serialize, Deserialize)]
struct MediaInfoFormat {
    nb_streams: usize,
    format_name: String,
    #[serde(deserialize_with = "deserialize_string_or_number")]
    duration: f32,
    #[serde(deserialize_with = "deserialize_string_or_number")]
    size: u64,
    #[serde(deserialize_with = "deserialize_string_or_number")]
    bit_rate: u64,
    probe_score: u8,
    #[serde(default)]
    tags: std::collections::BTreeMap<String, String>,
}

fn check_programs_exist(prog: &str) -> anyhow::Result<()> {
    if !Command::new(prog)
        .arg("-version")
        .output()
        .is_ok_and(|o| o.status.success())
    {
        bail!("'{prog}' doens't work cunt")
    }
    Ok(())
}

fn probe_file(ffprobe: &str, path: &str) -> anyhow::Result<MediaInfo> {
    let output = Command::new(ffprobe).args([
        "-v", "error",
        "-show_entries",
        "stream_tags:stream=index,codec_type,codec_name,avg_frame_rate,r_frame_rate:stream_disposition=default,attached_pic,dub,forced:format=duration,probe_score,bit_rate,size,nb_streams,format_name:format_tags",
        "-of", "json",
        path,
    ]).output()?;
    let value: MediaInfo = serde_json::from_slice(&output.stdout)?;

    Ok(value)
}

macro_rules! tasks {
    ( $( (($fmt:literal $(, $arg:expr)*); { $($body:tt)* }) ),+ $(,)? ) => {
        let mp = MultiProgress::new();
        let style_spinner = ProgressStyle::with_template("{spinner:.cyan} {msg}")?.tick_chars("⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏");
        let style_cirlce = ProgressStyle::with_template("{prefix} {msg}")?;
        let style_tick = ProgressStyle::with_template("{prefix} {msg}")?;

        let names = [$( format!($fmt $(, $arg)*)),*];

        let mut bars = Vec::new();

        for name in names {
            let bar = mp.add(ProgressBar::new_spinner());

            bar.set_style(style_cirlce.clone());
            bar.set_message(name.to_string());
            bar.set_prefix("○");

            bars.push((name.to_string(), bar));
        }

        let mut bars = bars.into_iter().peekable();

        $(
            let bar = bars.next().unwrap();
            bar.1.set_style(style_spinner.clone());
            bar.1.enable_steady_tick(std::time::Duration::from_millis(50));

            $($body)*

            std::thread::sleep(std::time::Duration::from_millis(250));

            bar.1.set_style(style_tick.clone());
            bar.1.set_prefix("✔");
            bar.1.finish();
            if bars.peek().is_some() {
                mp.clear().unwrap();
            }
        )+
    };
}

#[derive(Debug)]
struct Input<'a> {
    _input: &'a Path,
    pub path: String,
    pub name: String,
    pub name_full: String,
    pub parent: &'a Path,
}

impl<'a> Input<'a> {
    pub fn new(input: &'a Path) -> Self {
        Self {
            _input: input,
            path: input.absolutize().unwrap().to_string_lossy().into_owned(),
            name: input.file_stem().unwrap().to_string_lossy().into_owned(),
            name_full: input.file_name().unwrap().to_string_lossy().into_owned(),
            parent: input.parent().unwrap(),
        }
    }

    pub fn verify(&self) -> anyhow::Result<()> {
        if !std::fs::exists(self._input)? {
            bail!("fuck off and give me a real file");
        }
        Ok(())
    }
}

fn filter_streams(
    settings: &TranscodeSettings,
    media: &MediaInfo,
) -> (Vec<usize>, Vec<usize>, Vec<usize>, Option<usize>) {
    // TODO: IDEA:
    // change these to Vec<(usize, StreamDisposition)>
    let mut video_streams: Vec<usize> = vec![];
    let mut audio_streams: Vec<usize> = vec![];
    let mut subtitle_streams: Vec<usize> = vec![];
    let mut cover: Option<usize> = None;

    for stream in media.streams.iter() {
        // TODO: make branch for attachments
        match stream.codec_type.as_str() {
            "video" if settings.copy_cover && stream.disposition.attached_pic == 1 => {
                cover = Some(stream.index);
            }
            "video" if stream.disposition.attached_pic == 0 => {
                if let Some(settings) = &settings.video {
                    let formats = &settings.formats;
                    let formats = formats.is_empty() || formats.contains(&stream.codec_name);

                    let disposition = &settings.disposition;
                    let disposition = disposition.is_empty()
                        || disposition
                            .contains(StreamDisposition::from_ffprobe(&stream.disposition));

                    if formats && disposition {
                        video_streams.push(stream.index);
                    }
                }
            }
            "audio" | "subtitle" => {
                let (settings, streams) = if stream.codec_type == "audio" {
                    (&settings.audio, &mut audio_streams)
                } else {
                    (&settings.subtitles, &mut subtitle_streams)
                };
                if let Some(settings) = settings {
                    let formats = &settings.formats;
                    let formats = formats.is_empty() || formats.contains(&stream.codec_name);

                    let disposition = &settings.disposition;
                    let disposition = disposition.is_empty()
                        || disposition
                            .contains(StreamDisposition::from_ffprobe(&stream.disposition));

                    let languages = &settings.languages;
                    let languages = match stream.tags.get("language") {
                        Some(_) if languages.is_empty() => true,
                        Some(lang) => languages.contains(lang),
                        None if languages.is_empty() => true,
                        None => false,
                    };

                    if formats && disposition && languages {
                        streams.push(stream.index);
                    }
                }
            }
            &_ => (),
        }
    }

    (video_streams, audio_streams, subtitle_streams, cover)
}

fn seconds_to_ts(ts: usize) -> String {
    let hours = ts / 3600;
    let minutes = (ts % 3600) / 60;
    let seconds = ts % 60;
    format!("{:02}:{:02}:{:02}", hours, minutes, seconds)
}

fn create_jobs(
    input: &Input,
    settings: &TranscodeSettings,
    media: &MediaInfo,
    streams: (Vec<usize>, Vec<usize>, Vec<usize>, Option<usize>),
) -> (Vec<TranscodeJob>, Vec<String>) {
    let (video_streams, audio_streams, subtitle_streams, cover) = streams;

    let mut jobs: Vec<TranscodeJob> = vec![];
    let mut ffconcat: Vec<String> = vec![];
    let tmp_path = PathBuf::from(&format!("{}~ffseg-transcode-tmp", input.path));

    if let Some(cover) = cover {
        let output = tmp_path.join("cover.jpg");
        let ffmpeg_args = format!(
            "-loglevel error -y -i '{}' -map 0:{} -frames:v 1 -c:v mjpeg -q:v 2 -progress pipe:1 -stats_period 0.1 '{}'",
            input.path,
            cover,
            output.display()
        );
        jobs.push(TranscodeJob::Cover {
            stream: cover,
            ffmpeg_args,
            output: output.into_string().unwrap(),
            status: TranscodeJobStatus::Pending,
        })
    }

    if let Some(audio_settings) = &settings.audio {
        let options = audio_settings
            .options
            .join(" ")
            .replace("{input.name}", &input.name)
            .replace("{input.name_full}", &input.name_full)
            .replace("{input.path}", &input.path);
        let filters = audio_settings
            .filters
            .join(":")
            .replace("{input.name}", &input.name)
            .replace("{input.name_full}", &input.name_full)
            .replace("{input.path}", &input.path);
        let filters = if filters.is_empty() {
            "".into()
        } else {
            format!("-af '{filters}'")
        };

        let mut ffmpeg_args = vec![format!("-loglevel error -y -i '{}'", input.path)];

        for stream in audio_streams.iter() {
            ffmpeg_args.push(format!("-map 0:{}", stream))
        }

        ffmpeg_args.push(format!(
            "-c:a {} {} {} -progress pipe:1 -stats_period 0.1 '{}'",
            audio_settings.codec,
            options,
            filters,
            tmp_path.join("audio.mka").display()
        ));

        jobs.push(TranscodeJob::Audio {
            streams: audio_streams.clone(),
            ffmpeg_args: ffmpeg_args.join(" "),
            output: tmp_path.join("audio.mka").into_string().unwrap(),
            status: TranscodeJobStatus::Pending,
        })
    }

    if let Some(video_settings) = &settings.video {
        if &video_settings.codec == "copy" {
            let stream_maps = video_streams
                .iter()
                .map(|s| format!("-map 0:{s}"))
                .collect::<Vec<String>>()
                .join(" ");

            let ffmpeg_args = format!(
                "-loglevel error -y -i '{}' {} -an -sn -dn -c:v copy -progress pipe:1 -stats_period 0.1 -nostats '{}'",
                input.path,
                stream_maps,
                tmp_path.join("video.mkv").display()
            );

            jobs.push(TranscodeJob::Video {
                index: 0,
                ts_start: "N/A".into(),
                ffmpeg_args,
                output: tmp_path.join("video.mkv").into_string().unwrap(),
                status: TranscodeJobStatus::Pending,
            });
        } else {
            let steps = media.format.duration as usize / settings.segment_length;
            let end = settings.segment_length * steps;

            let segment_length = seconds_to_ts(settings.segment_length);

            let options = video_settings
                .options
                .join(" ")
                .replace("{input.name}", &input.name)
                .replace("{input.name_full}", &input.name_full)
                .replace("{input.path}", &input.path);
            let filters = video_settings
                .filters
                .join(":")
                .replace("{input.name}", &input.name)
                .replace("{input.name_full}", &input.name_full)
                .replace("{input.path}", &input.path);
            let filters = if filters.is_empty() {
                "".into()
            } else {
                format!("-vf '{filters}'")
            };

            let stream_maps = video_streams
                .iter()
                .map(|s| format!("-map 0:{s}"))
                .collect::<Vec<String>>()
                .join(" ");

            ffconcat.push("ffconcat version 1.0".into());

            for (i, ts) in (0..=media.format.duration as i32)
                .step_by(settings.segment_length)
                .enumerate()
            {
                let start = seconds_to_ts(ts as usize);
                let file = tmp_path.join(format!("segment_{:03}.tmp.mkv", i));
                let ffmpeg_args = if ts as usize == end {
                    format!(
                        "-ss {} -loglevel error -y -i '{}' {} -an -sn -dn -c:v {} {} {} -progress pipe:1 -stats_period 0.1 -nostats '{}'",
                        start.clone(),
                        input.path,
                        stream_maps,
                        video_settings.codec,
                        options,
                        filters,
                        file.display()
                    )
                } else {
                    format!(
                        "-ss {} -loglevel error -y -i '{}' -t {} {} -an -sn -dn -c:v {} {} {} -progress pipe:1 -stats_period 0.1 -nostats '{}'",
                        start.clone(),
                        input.path,
                        segment_length,
                        stream_maps,
                        video_settings.codec,
                        options,
                        filters,
                        file.display()
                    )
                };

                ffconcat.push(format!("file '{}'", file.display()));

                jobs.push(TranscodeJob::Video {
                    index: i,
                    ts_start: start,
                    ffmpeg_args,
                    output: file.into_string().unwrap(),
                    status: TranscodeJobStatus::Pending,
                });
            }

            jobs.push(TranscodeJob::Concat {
                ffmpeg_args: format!(
                    "-loglevel error -f concat -safe 0 -y -i '{}' -map 0:v:0 -c:v copy -progress pipe:1 -stats_period 0.1 -nostats '{}'",
                    tmp_path.join("segments.ffconcat").display(),
                    tmp_path.join("video.mkv").display()
                ),
                output: tmp_path.join("video.mkv").into_string().unwrap(),
                status: TranscodeJobStatus::Pending,
            });
        }
    }

    let output = input.parent.join(
        settings
            .output
            .replace("{input.name}", &input.name)
            .replace("{input.name_full}", &input.name_full),
    );
    let (mut i_id_video, mut i_id_audio, mut i_id_cover) = (0, 0, 0);
    let mut mux_args = vec!["-loglevel error -y".into()];

    mux_args.push(format!("-i '{}'", input.path));

    if !video_streams.is_empty() {
        mux_args.push(format!("-i '{}'", tmp_path.join("video.mkv").display()));
        i_id_video = 1;
    }
    if !audio_streams.is_empty() {
        mux_args.push(format!("-i '{}'", tmp_path.join("audio.mka").display()));
        i_id_audio = i_id_video + 1;
    }
    if cover.is_some() {
        mux_args.push(format!("-i '{}'", tmp_path.join("cover.jpg").display()));
        i_id_cover = i_id_video.max(i_id_audio) + 1;
    }

    if settings.copy_attachments {
        mux_args.push("-map 0:t?".into());
    }

    if !video_streams.is_empty() {
        mux_args.push(format!("-map {i_id_video}:v"))
    }
    if !audio_streams.is_empty() {
        mux_args.push(format!("-map {i_id_audio}:a"))
    }
    if !subtitle_streams.is_empty() {
        for stream in &subtitle_streams {
            mux_args.push(format!("-map 0:{}", stream))
        }
    }
    if cover.is_some() {
        if output.extension().unwrap() == "mkv" {
            mux_args.push(format!(
                "-attach '{}' -metadata:s:t mimetype=image/jpeg -metadata:s:t filename=cover.jpg",
                tmp_path.join("cover.jpg").display()
            ));
        } else {
            mux_args.push(format!("-map {i_id_cover}:v -disposition:v:1 attached_pic"))
        }
    }

    mux_args.push(format!(
        "-map_chapters 0 -map_metadata 0 -c copy -progress pipe:1 -stats_period 0.1 -nostats '{}'",
        output.display()
    ));

    jobs.push(TranscodeJob::Mux {
        ffmpeg_args: mux_args.join(" "),
        output: output.into_string().unwrap(),
        status: TranscodeJobStatus::Pending,
    });

    (jobs, ffconcat)
}

#[derive(Debug)]
enum ProcEvent {
    Stdout(String),
    Stderr(String),
}

#[derive(Debug, Default)]
struct ProgressStats {
    pub frame: String,
    pub fps: String,
    pub bitrate: String,
    pub speed: String,
    pub total_size: String,
    pub out_time_us: String,
    pub out_time: String,
    pub progress: String,
}
fn report_osc_progress(state: u8, percent: u8) {
    print!("\x1b]9;4;{};{}\x1b\\", state, percent);
    let _ = std::io::stdout().flush();
}

fn transcode(
    settings: &TranscodeSettings,
    job_index: usize,
    jobs_total: usize,
    job: &TranscodeJob,
    pb: &ProgressBar,
    info: &MediaInfo,
) -> anyhow::Result<()> {
    let mut child = Command::new(&settings.ffmpeg)
        .env("SVT_LOG", "2")
        .args(shell_words::split(job.ffmpeg_args())?)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("Failed to start ffmpeg")?;

    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let duration = if matches!(job, TranscodeJob::Video { .. }) {
        settings.segment_length as f32
    } else {
        info.format.duration
    };

    let (tx, rx) = mpsc::channel();

    let tx_out = tx.clone();
    let stdout_thread = std::thread::spawn(move || {
        let reader = BufReader::new(stdout);

        for line in reader.lines() {
            match line {
                Ok(line) => {
                    if tx_out.send(ProcEvent::Stdout(line)).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    let tx_err = tx.clone();
    let stderr_thread = std::thread::spawn(move || {
        let reader = BufReader::new(stderr);

        for line in reader.lines() {
            match line {
                Ok(line) => {
                    if tx_err.send(ProcEvent::Stderr(line)).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    std::mem::drop(tx);

    let mut stats = ProgressStats::default();

    pb.set_prefix(format!(
        "{GREY}[{job_index}/{jobs_total}]{GREY:#} - {WHITE}{job}{WHITE:#}"
    ));
    for event in rx {
        match event {
            ProcEvent::Stderr(line) => pb.println(format!(
                "{GREY}[{job_index}/{jobs_total}]{GREY:#} {RED}[ERROR ~ {job}]:{RED:#} {line}"
            )),
            ProcEvent::Stdout(line) => {
                // println!("{line}");
                let Some((key, value)) = line.split_once('=') else {
                    continue;
                };
                match key {
                    "frame" => stats.frame = value.to_string(),
                    "fps" => stats.fps = value.to_string(),
                    "bitrate" => stats.bitrate = value.to_string(),
                    "total_size" => stats.total_size = value.to_string(),
                    "out_time" => stats.out_time = value.to_string(),
                    "out_time_us" => stats.out_time_us = value.to_string(),
                    "speed" => stats.speed = value.to_string(),
                    "progress" => stats.progress = value.to_string(),
                    &_ => (),
                }

                if key != "progress" {
                    continue;
                }
                if let Ok(out_time_us) = stats.out_time_us.parse::<u64>() {
                    let current_time = out_time_us as f32 / 1_000_000.0;
                    let percentage = (current_time / duration * 100.0).clamp(0.0, 100.0);
                    pb.set_position(percentage as u64);
                    report_osc_progress(1, percentage as u8);
                }
                let total_size = stats.total_size.parse::<u64>().unwrap_or(0);
                let msg = format!(
                    "{BLUE}frame={BLUE:#}{} | {BLUE}fps={BLUE:#}{} | {BLUE}bitrate={BLUE:#}{} | {BLUE}total_size={BLUE:#}{} | {BLUE}time={BLUE:#}{} | {BLUE}speed={BLUE:#}{}",
                    stats.frame,
                    stats.fps,
                    stats.bitrate,
                    HumanBytes(total_size),
                    stats.out_time,
                    stats.speed
                );
                pb.set_message(msg);
                pb.tick();
            }
        }
    }

    stderr_thread.join().unwrap();
    stdout_thread.join().unwrap();

    if !(stats.progress == "end" && child.wait()?.success()) {
        return Err(anyhow!(""));
    }

    pb.set_position(100);
    Ok(())
}

fn new_transcode(
    input: &Input,
    args: Args,
    temp_dir: &Path,
) -> anyhow::Result<(TranscodeSettings, Vec<TranscodeJob>, MediaInfo)> {
    let config = load_config(&args.config)?;

    let ffmpeg = match args.ffmpeg {
        Some(f) => f,
        None => config.ffmpeg.clone(),
    };
    let ffprobe = match args.ffprobe {
        Some(f) => f,
        None => config.ffprobe.clone(),
    };

    let mut profile = match config
        .profiles
        .get(&args.profile.context("no profile provided")?)
    {
        Some(p) => p.clone(),
        None => bail!("profile does not exist"),
    };

    if let Some(value) = args.segment_length {
        profile.segment_length = value
    }
    if let Some(value) = args.output {
        profile.output = value
    }

    c_println!(blue, "Preflight tasks....");
    tasks![
        (
            ("Creating transcode settings");
            { let settings = TranscodeSettings::new(ffmpeg, ffprobe, profile); }
        ),
        (
            ("Verifying 'ffmpeg'");
            { check_programs_exist(&settings.ffmpeg)?; }
        ),
        (
            ("Verifying 'ffprobe'");
            { check_programs_exist(&settings.ffprobe)?; }
        ),
        (
            ("Creating temp dir");
            { std::fs::create_dir(temp_dir)?; }
        ),
        (
            ("Creating setting.json");
            { std::fs::write(temp_dir.join("settings.json"), serde_json::to_string_pretty(&settings)?)?; }
        ),
        (
            ("Probing input");
            {
                let media_info = probe_file(&settings.ffprobe, &input.path)?;
                std::fs::write(
                    temp_dir.join("media-info.json"),
                    serde_json::to_string_pretty(&media_info)?,
                )?;
            }
        ),
        (
            ("Creating transcode jobs");
            {
                let streams = filter_streams(&settings, &media_info);
                let (jobs, ffconcat) = create_jobs(input, &settings, &media_info, streams);
                std::fs::write(
                    temp_dir.join("jobs.json"),
                    serde_json::to_string_pretty(&jobs)?,
                )?;
                if !ffconcat.is_empty() {
                    std::fs::write(
                        temp_dir.join("segments.ffconcat"),
                        ffconcat.join("\n"),
                    )?;
                }
            }
        )
    ];

    Ok((settings, jobs, media_info))
}

fn resume(temp_dir: &Path) -> anyhow::Result<(TranscodeSettings, Vec<TranscodeJob>, MediaInfo)> {
    c_println!(blue, "Recovering Info...");

    let settings = serde_json::from_str(&std::fs::read_to_string(temp_dir.join("settings.json"))?)?;
    let jobs = serde_json::from_str(&std::fs::read_to_string(temp_dir.join("jobs.json"))?)?;
    let media_info =
        serde_json::from_str(&std::fs::read_to_string(temp_dir.join("media-info.json"))?)?;

    c_println!(blue, "Resuming...");
    Ok((settings, jobs, media_info))
}

fn main() -> anyhow::Result<()> {
    let args: Args = Args::parse();

    let input = Input::new(&args.input);
    input.verify()?;

    let temp_dir = PathBuf::from(format!("{}~ffseg-transcode-tmp", input.name_full));

    let (settings, mut jobs, media_info) = match args.resume {
        true => {
            if !temp_dir.exists() {
                bail!("No job to resume cunt")
            }
            resume(&temp_dir)?
        }
        false => {
            if temp_dir.exists() {
                bail!(
                    "Job already exists for this file cunt. Resume the old job, or delete the temp dir and start a new job."
                )
            }
            new_transcode(&input, args.clone(), &temp_dir)?
        }
    };

    c_println!(blue, "\n\nTranscode Jobs....");

    let pb = ProgressBar::new(100);
    pb.set_style(
        ProgressStyle::default_bar()
            .template(
                "{prefix}\n\
                [{bar:100.green}] {pos:>3}% [{dim}elapsed={style_reset}{elapsed_precise:.bold} | {dim}eta={style_reset}{eta_precise:.bold}]\n\
                {msg}",
            )?
            .progress_chars("⣿⣀"),
    );

    let len = jobs.len();

    // let mut ready_to_concat = false;
    // let mut ready_to_mux = false;
    let mut attempts = 0;
    let mut idx = 0;
    let mut err: bool;

    loop {
        if idx >= jobs.len() {
            break;
        }
        let index = idx + 1;

        if matches!(jobs[idx].status(), TranscodeJobStatus::Done) {
            pb.println(format!(
                "{GREY}[{index}/{len}]{GREY:#} {BLUE}[SKIP ~ {}]:{BLUE:#} Job Skipped",
                jobs[idx],
            ));
            idx += 1;
            continue;
        }

        // if (matches!(jobs[idx], TranscodeJob::Concat { .. }) && !ready_to_concat)
        //     || (matches!(jobs[idx], TranscodeJob::Mux { .. }) && !ready_to_mux)
        // {
        //     eprintln!(
        //         "{GREY}[{index}/{len}]{GREY:#} {RED}[ERROR ~ {}]:{RED:#} Not ready for this job, but somehow here????",
        //         jobs[idx],
        //     );
        //     jobs[idx].set_status(TranscodeJobStatus::Error);
        //     std::fs::write(
        //         temp_dir.join("jobs.json"),
        //         serde_json::to_string_pretty(&jobs)?,
        //     )?;
        //     break;
        // }

        if attempts > MAX_ATTEMPTS {
            pb.println(format!(
                "{GREY}[{index}/{len}]{GREY:#} {RED}[ERROR ~ {}]:{RED:#} Max attempts reached",
                jobs[idx]
            ));
            break;
        } else if attempts > 1 {
            pb.println(format!(
                "{GREY}[{index}/{len}]{GREY:#} {AMBER}[RETRYING ~ {}]:{AMBER:#} Attempt #{attempts}",
                jobs[idx]
            ));
        }

        pb.reset();

        report_osc_progress(1, 0);
        match transcode(&settings, index, len, &jobs[idx], &pb, &media_info) {
            Ok(()) => {
                jobs[idx].set_status(TranscodeJobStatus::Done);
                pb.println(format!(
                    "{GREY}[{index}/{len}]{GREY:#} {GREEN}[DONE ~ {}]:{GREEN:#} Job Complete in {BLUE}{}{BLUE:#}",
                    jobs[idx],
                    HumanDuration(pb.elapsed())
                ));
                report_osc_progress(1, 100);
                err = false;
            }
            Err(_) => {
                jobs[idx].set_status(TranscodeJobStatus::Error);
                pb.println(format!(
                    "{GREY}[{index}/{len}]{GREY:#} {RED}[ERROR ~ {}]:{RED:#} Job Failed",
                    jobs[idx],
                ));
                report_osc_progress(2, 100);
                err = true;
            }
        }
        report_osc_progress(0, 0);

        std::fs::write(
            temp_dir.join("jobs.json"),
            serde_json::to_string_pretty(&jobs)?,
        )?;

        if err {
            std::fs::remove_file(jobs[idx].output())?;
            attempts += 1;
            continue;
        }

        attempts = 1;
        idx += 1;
    }

    c_println!(blue, "\n\nCleanup...");
    tasks![( ("Removing '{}'", temp_dir.display()); { std::fs::remove_dir_all(&temp_dir)?; } )];

    Ok(())
}
