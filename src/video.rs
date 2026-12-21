//! Preparing a video to be played as it is (`--normal`).

use crate::wayland::video::probe;
use std::io::{BufRead, BufReader, ErrorKind, IsTerminal, Write};
use std::path::Path;
use std::process::{Command, Stdio};

type Res<T> = Result<T, String>;

pub struct Options {
    pub fps: Option<f64>,
    pub start: f64,
    pub duration: Option<f64>,
}

/// Puts a video that suits a screen of this size at `output`.
///
/// Pixels the screen cannot show only cost memory and power, so larger videos are shrunk
/// once. Everything else is used unchanged if the player can read it.
pub fn prepare(input: &Path, output: &Path, screen: (usize, usize), o: &Options) -> Res<()> {
    let known = probe(input);
    let whole = o.fps.is_none() && o.start == 0.0 && o.duration.is_none();
    let fits = known.as_ref().is_ok_and(|&(w, h)| w <= screen.0 && h <= screen.1);
    if whole && fits {
        println!("The video fits your screen, so it is used unchanged.");
        return keep(input, output);
    }
    match shrink(input, output, screen, o) {
        Err(Failure::NoFfmpeg) => match known {
            Ok(_) if whole => {
                println!("Install ffmpeg to fit this video to your screen; the original uses more memory.");
                keep(input, output)
            }
            Ok(_) => Err("--fps, --start and --duration need ffmpeg with --normal".into()),
            Err(why) => Err(format!("{why}.\nOnly H.264 .mp4 files work without ffmpeg.")),
        },
        Err(Failure::Other(e)) => Err(e),
        Ok(()) => Ok(()),
    }
}

/// Keeps the file without using more disk space if possible: it then survives when the
/// original is deleted.
fn keep(input: &Path, output: &Path) -> Res<()> {
    let _ = std::fs::remove_file(output);
    let input = std::fs::canonicalize(input).map_err(|e| e.to_string())?;
    if std::fs::hard_link(&input, output).is_ok() {
        return Ok(());
    }
    let partial = output.with_extension("part");
    std::fs::copy(&input, &partial)
        .and_then(|_| std::fs::rename(&partial, output))
        .map_err(|e| format!("cannot write {}: {e}", output.display()))
}

enum Failure {
    NoFfmpeg,
    Other(String),
}

fn started<T>(r: std::io::Result<T>) -> Result<T, Failure> {
    r.map_err(|e| match e.kind() {
        ErrorKind::NotFound => Failure::NoFfmpeg,
        _ => Failure::Other(format!("cannot start ffmpeg: {e}")),
    })
}

fn filter((w, h): (usize, usize), fps: Option<f64>, info: &str) -> String {
    let get = |k: &str| info.lines().find_map(|l| l.strip_prefix(k)).unwrap_or_default().trim();
    let height: usize = get("height=").parse().unwrap_or(0);
    let yuv = get("pix_fmt=").starts_with("yuv") || get("pix_fmt=").starts_with("nv");
    // Keep the colours as they are where the player understands them.
    let (tag, convert) = match get("color_space=") {
        "bt709" => ("bt709", ""),
        "smpte170m" | "bt470bg" => ("smpte170m", ""),
        "" | "unknown" if yuv && height >= 720 => ("bt709", ""),
        "" | "unknown" if yuv => ("smpte170m", ""),
        _ => ("", ":out_color_matrix=bt709"),
    };
    let mut f = String::new();
    if let Some(fps) = fps {
        f += &format!("fps={fps},");
    }
    if !tag.is_empty() {
        f += &format!("setparams=colorspace={tag},");
    }
    f += &format!("crop='min(iw,ih*{w}/{h})':'min(ih,iw*{h}/{w})',");
    f += &format!("scale='2*trunc(min(iw,{w})/2)':'2*trunc(min(ih,{h})/2)'");
    f += &format!(":flags=lanczos+accurate_rnd+full_chroma_int{convert}:out_range=tv,format=yuv420p");
    f
}

/// Shrinks (never enlarges) and re-encodes with ffmpeg, without visible loss.
fn shrink(input: &Path, output: &Path, screen: (usize, usize), o: &Options) -> Result<(), Failure> {
    let entries = "stream=height,pix_fmt,color_space:format=duration";
    let info = started(
        Command::new("ffprobe")
            .args(["-v", "error", "-select_streams", "v:0", "-show_entries", entries, "-of", "default=nw=1"])
            .arg(input)
            .output(),
    )?;
    let info = String::from_utf8_lossy(&info.stdout).into_owned();
    if !info.contains("height=") {
        return Err(Failure::Other(format!("no video found in {}", input.display())));
    }
    let length = info.lines().find_map(|l| l.strip_prefix("duration=")?.parse::<f64>().ok()).unwrap_or(0.0) - o.start;
    let length = o.duration.map_or(length, |d| d.min(length));
    if o.start > 0.0 && length <= 0.0 {
        return Err(Failure::Other("--start is past the end of the video".into()));
    }

    println!("Fitting the video to {}x{}. This is only done once.", screen.0, screen.1);
    let partial = output.with_extension("part");
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-v", "error", "-nostdin", "-y", "-progress", "pipe:1", "-ss", &o.start.to_string()]);
    if let Some(d) = o.duration {
        cmd.args(["-t", &d.to_string()]);
    }
    cmd.arg("-i").arg(input).args(["-map", "0:v:0", "-vf", &filter(screen, o.fps, &info)]);
    // One reference and no B-frames: the player then needs the fewest pictures in memory.
    cmd.args(["-c:v", "libx264", "-preset", "fast", "-crf", "15", "-refs", "1", "-bf", "0", "-g", "600"]);
    cmd.args(["-movflags", "+faststart", "-f", "mp4"]).arg(&partial);
    let mut child = started(cmd.stdout(Stdio::piped()).spawn())?;
    let terminal = std::io::stdout().is_terminal();
    for line in BufReader::new(child.stdout.take().unwrap()).lines().map_while(Result::ok) {
        let done = line.strip_prefix("out_time_us=").and_then(|v| v.parse::<f64>().ok());
        if let Some(us) = done.filter(|_| terminal && length > 0.0) {
            print!("\rConverting... {:.0}%", (us / 1e4 / length).clamp(0.0, 100.0));
            let _ = std::io::stdout().flush();
        }
    }
    if terminal {
        println!();
    }
    let ok = child.wait().is_ok_and(|s| s.success());
    let result = match ok {
        false => Err("ffmpeg could not convert the video".to_string()),
        true => probe(&partial)
            .map(drop)
            .and_then(|_| std::fs::rename(&partial, output).map_err(|e| format!("cannot save the video: {e}"))),
    };
    result.map_err(|e| {
        let _ = std::fs::remove_file(&partial);
        Failure::Other(e)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colours_are_kept_or_converted() {
        let f = |info: &str| filter((1920, 1080), None, info);
        assert!(f("height=2160\npix_fmt=yuv420p\ncolor_space=unknown").starts_with("setparams=colorspace=bt709,"));
        assert!(f("height=480\npix_fmt=yuv420p\ncolor_space=unknown").starts_with("setparams=colorspace=smpte170m,"));
        assert!(f("height=2160\npix_fmt=yuv420p10le\ncolor_space=bt2020nc").contains(":out_color_matrix=bt709"));
        assert!(f("height=900\npix_fmt=bgra\ncolor_space=unknown").contains(":out_color_matrix=bt709"));
    }
}
