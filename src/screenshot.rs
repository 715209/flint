//! What happens to a captured image: PNG encoding, the clipboard and the screenshot folder.

use std::io;
use std::path::{Path, PathBuf};

use crate::capture::Shot;
use crate::config::Config;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    /// Pick an area of a frozen screen.
    Region,
    /// The focused window.
    Window,
    /// The focused output.
    Screen,
}

impl Kind {
    pub const ALL: [Kind; 3] = [Kind::Region, Kind::Window, Kind::Screen];

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "region" => Self::Region,
            "window" => Self::Window,
            "screen" => Self::Screen,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Region => "region",
            Self::Window => "window",
            Self::Screen => "screen",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Region => "Screenshot region",
            Self::Window => "Screenshot window",
            Self::Screen => "Screenshot screen",
        }
    }

    pub fn detail(self) -> &'static str {
        match self {
            Self::Region => "Select an area to copy or save",
            Self::Window => "Capture the focused window",
            Self::Screen => "Capture the current output",
        }
    }
}

pub fn encode_png(shot: &Shot) -> io::Result<Vec<u8>> {
    use image::ImageEncoder;
    use image::codecs::png::{CompressionType, FilterType, PngEncoder};
    let mut png = Vec::new();
    PngEncoder::new_with_quality(&mut png, CompressionType::Fast, FilterType::Adaptive)
        .write_image(
            &shot.rgba,
            shot.width,
            shot.height,
            image::ExtendedColorType::Rgba8,
        )
        .map_err(io::Error::other)?;
    Ok(png)
}

/// Offers the PNG on the clipboard; a background thread keeps serving it.
pub fn copy(png: Vec<u8>) -> io::Result<()> {
    use wl_clipboard_rs::copy::{MimeType, Options, Source};
    Options::new()
        .copy(
            Source::Bytes(png.into_boxed_slice()),
            MimeType::Specific("image/png".into()),
        )
        .map_err(io::Error::other)
}

/// Writes the PNG into the screenshot folder and returns its path.
pub fn save(png: &[u8], config: &Config) -> io::Result<PathBuf> {
    let dir = directory(config);
    std::fs::create_dir_all(&dir)?;
    let stamp = timestamp();
    // Two captures within a second get distinct names.
    use std::os::unix::fs::OpenOptionsExt;
    for n in 1.. {
        let name = match n {
            1 => format!("Screenshot from {stamp}.png"),
            n => format!("Screenshot from {stamp} ({n}).png"),
        };
        let path = dir.join(name);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(mut file) => {
                io::Write::write_all(&mut file, png)?;
                return Ok(path);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    unreachable!()
}

fn directory(config: &Config) -> PathBuf {
    match &config.screenshot_dir {
        Some(dir) => expand_home(dir),
        None => dirs::picture_dir()
            .or_else(|| dirs::home_dir().map(|h| h.join("Pictures")))
            .unwrap_or_default()
            .join("Screenshots"),
    }
}

fn expand_home(path: &str) -> PathBuf {
    match (path.strip_prefix("~/"), dirs::home_dir()) {
        (Some(rest), Some(home)) => home.join(rest),
        _ => Path::new(path).to_owned(),
    }
}

/// Local time as `2026-01-31 14-05-09`.
fn timestamp() -> String {
    let mut buf = [0u8; 32];
    let len = unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        libc::strftime(
            buf.as_mut_ptr().cast(),
            buf.len(),
            c"%Y-%m-%d %H-%M-%S".as_ptr(),
            &tm,
        )
    };
    String::from_utf8_lossy(&buf[..len]).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saves_distinct_files_and_round_trips_the_image() {
        let dir = std::env::temp_dir().join(format!("flint-shots-{}", std::process::id()));
        let config = Config {
            screenshot_dir: Some(dir.to_string_lossy().into_owned()),
            ..Config::default()
        };
        let shot = Shot {
            width: 2,
            height: 1,
            rgba: vec![255, 0, 0, 255, 0, 0, 255, 255],
        };
        let png = encode_png(&shot).unwrap();
        // Same second or not, the two files must not collide.
        let first = save(&png, &config).unwrap();
        let second = save(&png, &config).unwrap();
        assert_ne!(first, second);

        let decoded = image::load_from_memory(&std::fs::read(&first).unwrap())
            .unwrap()
            .to_rgba8();
        assert_eq!(decoded.as_raw(), &shot.rgba);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn timestamp_is_filename_safe() {
        let stamp = timestamp();
        assert_eq!(stamp.len(), 19);
        assert!(!stamp.contains([':', '/']));
    }

    #[test]
    fn kind_names_round_trip() {
        for kind in Kind::ALL {
            assert_eq!(Kind::parse(kind.as_str()), Some(kind));
        }
    }
}
