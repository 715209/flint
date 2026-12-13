use wl_clipboard_rs::copy::{MimeSource, MimeType, Options, Source};

/// Puts `text` on the Wayland clipboard; `sensitive` marks it as a password
/// (adds mime `x-kde-passwordManagerHint` = "secret") so clipboard managers skip it.
#[allow(dead_code)]
pub fn copy_text(text: String, sensitive: bool) {
    copy_with_mime(text.into_bytes(), MimeType::Text, sensitive);
}

/// Same for arbitrary data offered under `mime` (e.g. "image/png").
pub fn copy(data: Vec<u8>, mime: &str, sensitive: bool) {
    copy_with_mime(data, MimeType::Specific(mime.to_owned()), sensitive);
}

fn copy_with_mime(data: Vec<u8>, mime: MimeType, sensitive: bool) {
    std::thread::spawn(move || {
        if let Err(error) = Options::new().copy_multi(mime_sources(data, mime, sensitive)) {
            eprintln!("flint: clipboard copy failed: {error}");
        }
    });
}

fn mime_sources(data: Vec<u8>, mime: MimeType, sensitive: bool) -> Vec<MimeSource> {
    let mut sources = vec![MimeSource {
        source: Source::Bytes(data.into_boxed_slice()),
        mime_type: mime,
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
    fn text_source_offers_text_mimes_and_password_hint_when_sensitive() {
        let normal = mime_sources(b"contents".to_vec(), MimeType::Text, false);
        assert_eq!(
            normal,
            vec![MimeSource {
                source: Source::Bytes(b"contents".to_vec().into_boxed_slice()),
                mime_type: MimeType::Text,
            }]
        );

        let sensitive = mime_sources(b"contents".to_vec(), MimeType::Text, true);
        assert_eq!(
            sensitive,
            vec![
                MimeSource {
                    source: Source::Bytes(b"contents".to_vec().into_boxed_slice()),
                    mime_type: MimeType::Text,
                },
                MimeSource {
                    source: Source::Bytes(b"secret".to_vec().into_boxed_slice()),
                    mime_type: MimeType::Specific("x-kde-passwordManagerHint".into()),
                },
            ]
        );

        let image = mime_sources(
            b"image".to_vec(),
            MimeType::Specific("image/png".into()),
            false,
        );
        assert_eq!(
            image,
            vec![MimeSource {
                source: Source::Bytes(b"image".to_vec().into_boxed_slice()),
                mime_type: MimeType::Specific("image/png".into()),
            }]
        );
    }
}
