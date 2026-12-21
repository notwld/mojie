//! mojie (文字絵, "letter picture"): video in, live wallpaper out, in ASCII or as it is.

// Index loops mirror the notation of the H.264 specification.
#![allow(clippy::needless_range_loop)]

mod clip;
mod convert;
mod desktop;
mod font;
mod h264;
mod mp4;
mod sys;
mod video;
mod wayland;

use desktop::Desktop;
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use wayland::Layer;

const HELP: &str = "\
mojie - turns a video into a live wallpaper, drawn with letters or as it is

USAGE
  mojie VIDEO [OPTIONS]            convert (once) and set as wallpaper
  mojie VIDEO --normal             the same without letters: a normal live wallpaper
  mojie convert VIDEO [OPTIONS]    only convert
  mojie play CLIP [--layer L]      play a clip or an H.264 .mp4 in the foreground
  mojie export CLIP OUT.mp4        save a clip as a normal video (needs ffmpeg)
  mojie stop                       stop the wallpaper, also at login

A new wallpaper replaces the one before it.

LOOK (letters only, except --resolution)
  -s, --size N          letter size in pixels (default 8)
  -c, --color C         \"source\" for the video's colours, or one like \"#00ff88\"
  -b, --background C    background colour (default #000000)
      --chars TEXT      characters to use (default: all 95 printable ASCII)
      --font FILE       another monospace .ttf font
      --gamma N         above 1 darkens, below 1 brightens (default 1)
      --invert          dark letters for bright areas; for light backgrounds
  -r, --resolution WxH  default: your largest monitor

VIDEO
  -n, --normal          show the video itself at full quality, without letters
      --fps N           default: the video's own (with letters: at most 30)
      --start S         start at this second
      --duration S      use only this many seconds

OTHER
  -o, --output FILE     where to save the clip (default: ~/Videos/mojie)
      --force           convert again even if a saved clip exists
      --layer L         background or bottom (default: bottom on KDE)
      --keep-icons      KDE: keep desktop icons visible, using Plasma's video
                        wallpaper plugin (needs ffmpeg and more memory)
  -h, --help / -V, --version
";

type Res<T> = Result<T, String>;

struct Args {
    /// Positional arguments.
    words: Vec<String>,
    o: convert::Options,
    resolution: Option<(usize, usize)>,
    output: Option<PathBuf>,
    force: bool,
    layer: Option<Layer>,
    keep_icons: bool,
    normal: bool,
    /// An option that only makes sense with letters.
    letters: Option<String>,
}

fn color(s: &str) -> Res<[u8; 3]> {
    let hex = s.trim_start_matches('#');
    let v = u32::from_str_radix(hex, 16).ok().filter(|_| hex.is_ascii());
    match (v, hex.len()) {
        (Some(v), 6) => Ok([(v >> 16) as u8, (v >> 8) as u8, v as u8]),
        (Some(v), 3) => Ok([v >> 8, v >> 4 & 15, v & 15].map(|c| c as u8 * 17)),
        _ => Err(format!("\"{s}\" is not a colour like #00ff88")),
    }
}

fn parse(mut raw: impl Iterator<Item = String>) -> Res<Args> {
    let mut a = Args {
        words: vec![],
        o: convert::Options {
            font_size: 8.0,
            font: None,
            color: None,
            background: [0; 3],
            chars: (' '..='~').collect(),
            gamma: 1.0,
            invert: false,
            fps: None,
            start: 0.0,
            duration: None,
        },
        resolution: None,
        output: None,
        force: false,
        layer: None,
        keep_icons: false,
        normal: false,
        letters: None,
    };
    while let Some(arg) = raw.next() {
        // Accept both "--name value" and "--name=value".
        let (name, mut inline) = match arg.split_once('=') {
            Some((n, v)) if n.starts_with("--") => (n.to_string(), Some(v.to_string())),
            _ => (arg, None),
        };
        let mut value = || inline.take().or_else(|| raw.next()).ok_or(format!("{name} needs a value"));
        let number = |v: String, min: f64, max: f64| match v.parse::<f64>() {
            Ok(n) if (min..=max).contains(&n) => Ok(n),
            _ => Err(format!("{name} must be a number from {min} to {max}")),
        };
        const LETTERS: [&str; 11] = [
            "-s",
            "--size",
            "--font-size",
            "-c",
            "--color",
            "-b",
            "--background",
            "--chars",
            "--font",
            "--gamma",
            "--invert",
        ];
        if LETTERS.contains(&&name[..]) {
            a.letters = Some(name.clone());
        }
        match &name[..] {
            "-s" | "--size" | "--font-size" => a.o.font_size = number(value()?, 4.0, 200.0)? as f32,
            "-c" | "--color" => {
                let v = value()?;
                a.o.color = if v == "source" { None } else { Some(color(&v)?) };
            }
            "-b" | "--background" => a.o.background = color(&value()?)?,
            "--chars" => a.o.chars = value()?,
            "--font" => a.o.font = Some(value()?.into()),
            "--gamma" => a.o.gamma = number(value()?, 0.05, 20.0)? as f32,
            "--invert" => a.o.invert = true,
            "--fps" => a.o.fps = Some(number(value()?, 1.0, 240.0)?),
            "--start" => a.o.start = number(value()?, 0.0, 1e6)?,
            "--duration" => a.o.duration = Some(number(value()?, 0.05, 1e6)?),
            "-r" | "--resolution" => {
                let v = value()?.to_lowercase();
                let size = v.split_once('x').and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)));
                let size =
                    size.filter(|&(w, h): &(usize, usize)| (16..=16384).contains(&w) && (16..=16384).contains(&h));
                a.resolution = Some(size.ok_or("--resolution must look like 1920x1080")?);
            }
            "-o" | "--output" => a.output = Some(value()?.into()),
            "--force" => a.force = true,
            "--keep-icons" => a.keep_icons = true,
            "-n" | "--normal" => a.normal = true,
            "--layer" => {
                a.layer = Some(match &value()?[..] {
                    "background" => Layer::Background,
                    "bottom" => Layer::Bottom,
                    _ => return Err("--layer must be background or bottom".into()),
                })
            }
            "--" => a.words.extend(raw.by_ref()),
            n if n.starts_with('-') && n.len() > 1 => return Err(format!("unknown option {n}; see mojie --help")),
            _ => a.words.push(name),
        }
    }
    if let Some(name) = a.letters.as_ref().filter(|_| a.normal) {
        return Err(format!("{name} is for letters and does not go with --normal"));
    }
    Ok(a)
}

/// The clip's file name changes whenever the video or an option changes.
fn clip_path(input: &Path, size: (usize, usize), o: &convert::Options, normal: bool) -> Res<PathBuf> {
    let full = std::fs::canonicalize(input).map_err(|e| format!("cannot open {}: {e}", input.display()))?;
    let meta = std::fs::metadata(&full).map_err(|e| e.to_string())?;
    let mut h = std::hash::DefaultHasher::new();
    (env!("CARGO_PKG_VERSION"), &full, meta.len(), meta.modified().ok(), size).hash(&mut h);
    (o.font_size.to_bits(), &o.font, o.color, o.background, &o.chars, o.gamma.to_bits(), o.invert).hash(&mut h);
    (o.fps.map(f64::to_bits), o.start.to_bits(), o.duration.map(f64::to_bits)).hash(&mut h);
    let stem = full.file_stem().unwrap_or_default().to_string_lossy();
    let dir = desktop::home().join("Videos/mojie");
    let kind = if normal { "normal.mp4" } else { "mojie" };
    Ok(dir.join(format!("{stem}-{:08x}.{kind}", h.finish() as u32)))
}

fn convert(a: &Args) -> Res<PathBuf> {
    let [input] = &a.words[..] else { return Err("give me exactly one video; see mojie --help".into()) };
    let input = Path::new(input);
    let size = a.resolution.or_else(wayland::screen_size).unwrap_or((1920, 1080));
    let output = match &a.output {
        Some(o) => o.clone(),
        None => clip_path(input, size, &a.o, a.normal)?,
    };
    let usable = || match a.normal {
        true => wayland::video::probe(&output).is_ok(),
        false => clip::Reader::open(&output).is_ok(),
    };
    if a.output.is_none() && !a.force && usable() {
        println!("Already converted: {}", output.display());
        return Ok(output);
    }
    if let Some(dir) = output.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    }
    if a.normal {
        if output.exists() && std::fs::canonicalize(&output).ok() == std::fs::canonicalize(input).ok() {
            return Err("the output would overwrite the video".into());
        }
        let o = video::Options { fps: a.o.fps, start: a.o.start, duration: a.o.duration };
        video::prepare(input, &output, size, &o)?;
    } else {
        convert::convert(input, &output, size.0, size.1, &a.o)?;
    }
    let mb = std::fs::metadata(&output).map_or(0, |m| m.len()) as f64 / 1e6;
    println!("Saved {} ({mb:.1} MB)", output.display());
    Ok(output)
}

fn set(a: &Args) -> Res<()> {
    let desktop = desktop::detect();
    if a.keep_icons {
        if desktop != Desktop::Kde {
            return Err("--keep-icons is only needed on KDE Plasma".into());
        }
        if !desktop::plasma_plugin_installed() {
            return Err("--keep-icons needs a Plasma plugin. Install it, then try again:\n  \
                 yay -S plasma6-wallpapers-smart-video-wallpaper-reborn"
                .into());
        }
        let clip = convert(a)?;
        let video = clip.with_extension("mp4");
        if !a.normal && (a.force || !video.is_file()) {
            export(&clip, &video)?;
        }
        desktop::apply_plasma_video(&video)?;
        desktop::forget_player();
        return Ok(());
    }
    let clip = convert(a)?;
    // On KDE, clicking the desktop would raise it above a background window.
    let default = if desktop == Desktop::Kde { Layer::Bottom } else { Layer::Background };
    let layer = if a.layer.unwrap_or(default) == Layer::Bottom { "bottom" } else { "background" };
    desktop::apply(&clip, desktop, layer)
}

fn export(clip: &Path, output: &Path) -> Res<()> {
    let mut r = clip::Reader::open(clip)?;
    let painter = clip::Painter { header: r.header.clone() };
    let h = &painter.header;
    let partial = output.with_extension("part.mp4");
    let mut child = Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-f", "rawvideo", "-pix_fmt", "bgr0", "-s", &format!("{}x{}", h.width, h.height)])
        .args(["-framerate", &format!("1000000/{}", h.frame_us), "-i", "-", "-c:v", "libx264", "-crf", "20"])
        .args(["-vf", "pad=ceil(iw/2)*2:ceil(ih/2)*2,scale=out_color_matrix=bt709:out_range=tv,format=yuv420p"])
        .args(["-colorspace", "bt709", "-color_primaries", "bt709", "-color_trc", "bt709", "-movflags", "+faststart"])
        .arg(&partial)
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|_| "saving as .mp4 needs ffmpeg, which is not installed")?;
    let mut pipe = child.stdin.take().unwrap();
    let mut px = vec![0u32; h.width * h.height];
    let mut dirty: Vec<usize> = (0..r.cells.len()).collect();
    for _ in 0..h.frames {
        r.advance(|i| dirty.push(i))?;
        for i in dirty.drain(..) {
            painter.cell(&mut px, i, r.cells[i]);
        }
        let bytes: Vec<u8> = px.iter().flat_map(|p| p.to_le_bytes()).collect();
        if pipe.write_all(&bytes).is_err() {
            break; // ffmpeg stopped and has printed why
        }
    }
    drop(pipe);
    if !child.wait().is_ok_and(|s| s.success()) {
        let _ = std::fs::remove_file(&partial);
        return Err("ffmpeg could not write the video".into());
    }
    std::fs::rename(&partial, output).map_err(|e| e.to_string())?;
    println!("Saved {}", output.display());
    Ok(())
}

fn run() -> Res<()> {
    let raw: Vec<String> = std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned()).collect();
    if raw.is_empty() || raw.iter().any(|a| a == "-h" || a == "--help") {
        print!("{HELP}");
        return Ok(());
    }
    if raw.iter().any(|a| a == "-V" || a == "--version") {
        println!("mojie {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    let mut a = parse(raw.into_iter())?;
    let command = a.words.first().cloned().unwrap_or_default();
    if ["set", "convert", "play", "export", "stop"].contains(&&command[..]) {
        a.words.remove(0);
    }
    match (&command[..], &a.words[..]) {
        ("stop", []) => {
            desktop::stop();
            Ok(())
        }
        ("play", [clip]) => {
            let (path, layer) = (Path::new(clip), a.layer.unwrap_or(Layer::Background));
            if clip::is_clip(path) {
                let reader = clip::Reader::open(path)?;
                desktop::write_pid();
                wayland::play(reader, layer)
            } else {
                desktop::write_pid();
                wayland::video::play(path, layer)
            }
        }
        ("export", [clip, out]) => export(Path::new(clip), Path::new(out)),
        ("convert", _) => convert(&a).map(drop),
        ("play" | "export" | "stop", _) => Err("wrong number of arguments; see mojie --help".into()),
        _ => set(&a),
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}
