use wl_clipboard_rs::copy::{MimeSource, MimeType, Options, Source};

/// Puts `text` on the Wayland clipboard; `sensitive` marks it as a password
/// (adds mime `x-kde-passwordManagerHint` = "secret") so clipboard managers skip it.
#[allow(dead_code)]
pub fn copy_text(text: String, sensitive: bool) {
    copy(text.into_bytes(), "text/plain", sensitive);
}

/// Same for arbitrary data offered under `mime` (e.g. "image/png").
pub fn copy(data: Vec<u8>, mime: &str, sensitive: bool) {
    let mime = mime.to_owned();
    std::thread::spawn(move || {
        if let Err(error) = Options::new().copy_multi(mime_sources(data, &mime, sensitive)) {
            eprintln!("flint: clipboard copy failed: {error}");
        }
    });
}

fn mime_sources(data: Vec<u8>, mime: &str, sensitive: bool) -> Vec<MimeSource> {
    let mut sources = vec![MimeSource {
        source: Source::Bytes(data.into_boxed_slice()),
        mime_type: MimeType::Specific(mime.to_owned()),
    }];
    if sensitive {
        sources.push(MimeSource {
            source: Source::Bytes(b"secret".to_vec().into_boxed_slice()),
            mime_type: MimeType::Specific("x-kde-passwordManagerHint".into()),
        });
    }
    sources
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensitive_mime_source_adds_password_manager_hint() {
        let normal = mime_sources(b"contents".to_vec(), "text/plain", false);
        assert_eq!(
            normal,
            vec![MimeSource {
                source: Source::Bytes(b"contents".to_vec().into_boxed_slice()),
                mime_type: MimeType::Specific("text/plain".into()),
            }]
        );

        let sensitive = mime_sources(b"contents".to_vec(), "text/plain", true);
        assert_eq!(
            sensitive,
            vec![
                MimeSource {
                    source: Source::Bytes(b"contents".to_vec().into_boxed_slice()),
                    mime_type: MimeType::Specific("text/plain".into()),
                },
                MimeSource {
                    source: Source::Bytes(b"secret".to_vec().into_boxed_slice()),
                    mime_type: MimeType::Specific("x-kde-passwordManagerHint".into()),
                },
            ]
        );
    }
}
