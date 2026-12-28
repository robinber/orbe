//! The native panel shows only the publisher. Display the full Google answer,
//! citations and original suggestions together, on demand, in the default browser.

use std::{
    fs::{OpenOptions, Permissions},
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
};

use objc2_app_kit::NSWorkspace;
use objc2_foundation::{NSString, NSURL};
use tempfile::{Builder, TempDir};

use crate::{
    Result,
    voice::search::{Display, Page},
};

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}

fn document(page: &Page) -> String {
    let mut html = String::from(
        r#"<!doctype html><html lang="fr"><head><meta charset="utf-8">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'">
<meta name="referrer" content="no-referrer"><meta name="color-scheme" content="light dark">
<title>Orbe · Google Search</title>
<style>body{max-width:48rem;margin:3rem auto;padding:0 1rem;font:1.2rem/1.6 system-ui}.chips{display:flex;flex-wrap:wrap;gap:.5rem;margin-top:1.5rem}.chip{display:inline-block;padding:.35rem .8rem;border:1px solid currentColor;border-radius:999px;text-decoration:none;font-size:.95rem}</style></head><body><p>"#,
    );
    html.push_str(&escape(&page.answer));
    html.push_str("</p>");
    for source in &page.sources {
        html.push_str(r#"<p><a rel="noopener noreferrer" href=""#);
        html.push_str(&escape(source.url.as_str()));
        html.push_str(r#"">"#);
        html.push_str(&escape(&source.title));
        html.push_str("</a></p>");
    }
    if !page.suggestions.is_empty() {
        html.push_str(r#"<div class="chips">"#);
        for chip in &page.suggestions {
            html.push_str(r#"<a class="chip" rel="noopener noreferrer" href=""#);
            html.push_str(&escape(chip.url.as_str()));
            html.push_str(r#"">"#);
            html.push_str(&escape(&chip.title));
            html.push_str("</a>");
        }
        html.push_str("</div>");
    }
    html.push_str("</body></html>");
    html
}

fn write_page(page: &Page) -> Result<TempDir> {
    let private = Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir()?;
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(private.path().join("sources.html"))?;
    file.write_all(document(page).as_bytes())?;
    Ok(private)
}

impl Display {
    pub(super) fn label(&self) -> &str {
        match self {
            Self::Pending => "Checking online…",
            Self::Failed(message) => message,
            Self::Found(page) => page
                .sources
                .first()
                .map_or("Google Search", |source| source.title.as_str()),
            Self::Codex(source) => &source.title,
        }
    }

    pub(super) fn open(&self, directory: &mut Option<TempDir>) -> Result<()> {
        let url = match self {
            Self::Found(page) => {
                if directory.is_none() {
                    *directory = Some(write_page(page)?);
                }
                let path = directory
                    .as_ref()
                    .ok_or("missing source page")?
                    .path()
                    .join("sources.html");
                NSURL::fileURLWithPath(&NSString::from_str(path.to_str().ok_or("invalid path")?))
            }
            Self::Codex(source) => {
                let raw = source.url.as_str();
                if !raw.starts_with("https://") {
                    return Err("invalid source link".into());
                }
                NSURL::URLWithString(&NSString::from_str(raw)).ok_or("invalid source link")?
            }
            Self::Pending | Self::Failed(_) => return Ok(()),
        };
        if !NSWorkspace::sharedWorkspace().openURL(&url) {
            return Err("could not open web sources".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voice::search::{Citation, HttpsUrl};

    #[test]
    fn the_private_page_escapes_text_keeps_chips_and_disappears_on_drop() -> Result<()> {
        let page = Page {
            answer: "<script>alert('0')</script>".into(),
            sources: vec![Citation {
                title: "example.org".into(),
                url: HttpsUrl::parse("https://example.org/?a=1&b=2").unwrap(),
            }],
            suggestions: vec![Citation {
                title: "<b>stars</b>".into(),
                url: HttpsUrl::parse("https://www.google.com/search?q=stars").unwrap(),
            }],
        };
        let directory = write_page(&page)?;
        let path = directory.path().join("sources.html");
        let body = std::fs::read_to_string(&path)?;
        assert_eq!(std::fs::metadata(&path)?.permissions().mode() & 0o077, 0);
        assert_eq!(
            std::fs::metadata(directory.path())?.permissions().mode() & 0o077,
            0
        );
        assert!(body.contains("default-src 'none'") && !body.contains("<script>"));
        assert!(body.contains("&lt;script&gt;alert(&#x27;0&#x27;)&lt;/script&gt;"));
        assert!(body.contains(r#"href="https://example.org/?a=1&amp;b=2">example.org</a>"#));
        assert!(body.contains(
            r#"<a class="chip" rel="noopener noreferrer" href="https://www.google.com/search?q=stars">&lt;b&gt;stars&lt;/b&gt;</a>"#
        ));
        assert_eq!(body.matches("<style>").count(), 1);
        drop(directory);
        assert!(!path.try_exists()?);
        Ok(())
    }
}
