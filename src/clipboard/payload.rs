use crate::clipboard_image;
use crate::proto::ps_rpc::pico_connect::ClipboardUpdateEvent;

// Windows measures text/markup in JS UTF-16 units and encoded images in bytes.
pub(super) const LIMIT: usize = 1_000_000;
pub(crate) const MAX_BYTES: usize = 4 * LIMIT;
// Text and markup are each under LIMIT UTF-16 units, so under 3 bytes per unit;
// images are under LIMIT bytes. Nothing larger can pass validation.
pub(crate) const MAX_EVENT: usize = 2 * 3 * LIMIT + 128;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Payload {
    pub(crate) mime: String,
    pub(crate) text: String,
    pub(crate) data: Vec<u8>,
}

fn kind(mime: &str) -> Option<&'static str> {
    if plain(mime) || mime.eq_ignore_ascii_case("UTF8_STRING") {
        return Some("text/plain");
    }
    match mime.split(';').next()?.trim().to_ascii_lowercase().as_str() {
        "image/png" => Some("image/png"),
        "image/jpeg" => Some("image/jpeg"),
        "text/html" => Some("text/html"),
        "application/rtf" | "text/rtf" => Some("application/rtf"),
        _ => None,
    }
}

pub(crate) fn choose(formats: &[String]) -> Option<String> {
    if !allowed(formats.iter().map(String::as_str)) {
        return None;
    }
    [
        "image/png",
        "image/jpeg",
        "text/html",
        "application/rtf",
        "text/plain",
    ]
    .into_iter()
    .find_map(|wanted| formats.iter().find(|m| kind(m) == Some(wanted)).cloned())
}

fn plain(mime: &str) -> bool {
    matches!(
        mime.to_ascii_lowercase().replace(' ', "").as_str(),
        "text/plain" | "text/plain;charset=utf-8" | "text/plain;charset=utf8"
    )
}

pub(super) fn allowed<'a>(formats: impl Iterator<Item = &'a str>) -> bool {
    let mut supported = false;
    for mime in formats {
        let name = mime.to_ascii_lowercase();
        if [
            "password",
            "sensitive",
            "secret",
            "concealed",
            "x-kde-passwordmanagerhint",
            "x-kde-cutselection",
            "uri-list",
            "gnome-copied-files",
            "filetransfer",
            "file-transfer",
            "ignoreclipboard",
            "excludeclipboard",
            "keepass",
            "1password",
            "x-kde-clipboardhistory",
            "x-special/",
        ]
        .iter()
        .any(|m| name.contains(m))
        {
            return false;
        }
        supported |= kind(&name).is_some();
    }
    supported
}

pub(super) fn valid(text: &str) -> bool {
    !text.is_empty()
        && text.len() < MAX_BYTES
        && text.encode_utf16().count() < LIMIT
        && !text.contains('\0')
        && !text.trim_start().to_ascii_lowercase().starts_with("file:")
}

pub(super) fn plain_value(text: String) -> Option<Payload> {
    valid(&text).then(|| Payload {
        mime: "text/plain".into(),
        text,
        data: vec![],
    })
}

pub(super) fn rich(mime: &str, data: Vec<u8>, text: String) -> Option<Payload> {
    if !text.is_empty() && !valid(&text) {
        return None;
    }
    if data.is_empty() {
        return plain_value(text);
    }
    if data.len() >= MAX_BYTES {
        return None;
    }
    let markup = std::str::from_utf8(&data).ok()?;
    if markup.contains('\0') || markup.encode_utf16().count() >= LIMIT {
        return None;
    }
    Some(Payload {
        mime: mime.into(),
        text,
        data,
    })
}

// Only called by the display worker. Never parse markup or launch a viewer.
pub(crate) fn from_parts(mime: &str, data: Vec<u8>, text: Option<String>) -> Option<Payload> {
    let mime = kind(mime)?;
    match mime {
        "text/plain" => plain_value(String::from_utf8(data).ok()?),
        "image/png" | "image/jpeg" => {
            let (mime, data) = clipboard_image::normalize(mime, data, true)?;
            Some(Payload {
                mime,
                data,
                text: String::new(),
            })
        }
        _ => rich(mime, data, text.unwrap_or_default()),
    }
}

pub(super) fn incoming(ev: ClipboardUpdateEvent) -> Option<Payload> {
    let mime = kind(&ev.mime_type)?;
    match mime {
        "text/plain" if ev.data.is_empty() || ev.data == ev.text.as_bytes() => plain_value(ev.text),
        "text/html" | "application/rtf" => rich(mime, ev.data, ev.text),
        "image/png" | "image/jpeg" if !ev.data.is_empty() && ev.data.len() < LIMIT => {
            // Full image validation is done off the transport thread before writing.
            Some(Payload {
                mime: mime.into(),
                data: ev.data,
                text: String::new(),
            })
        }
        _ => None,
    }
}
