//! The clipboard of the Mac: what the front end lends the guest's.
//!
//! The two are one clipboard to the user. What is on the Mac's is offered to the
//! guest by kind and read only when the guest asks for it (macOS may ask the user
//! first). What the guest copies goes to the Mac's when it closes the clipboard.

use std::path::PathBuf;
use std::sync::OnceLock;

/// One thing both sides can hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipKind {
    /// Plain text.
    Text,
    /// An HTML fragment.
    Html,
    /// A picture.
    Image,
    /// Files.
    Files,
}

/// The same copy in one form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipItem {
    /// Plain text, with `\n` line ends.
    Text(String),
    /// An HTML fragment.
    Html(String),
    /// A packed DIB: a bitmap header, its colour table and the pixels.
    Image(Vec<u8>),
    /// Files of the Mac.
    Files(Vec<PathBuf>),
}

/// The Mac's clipboard. Called from guest threads.
pub trait HostClipboard: Send + Sync {
    /// Goes up whenever any program changes the clipboard.
    fn change_count(&self) -> i64;
    /// What the clipboard holds, without reading it.
    fn kinds(&self) -> Vec<ClipKind>;
    /// Read one kind; `None` when it is gone or refused.
    ///
    /// shortcut: the caller holds the WinAPI state meanwhile, so the guest stands
    /// still while macOS asks the user; hand it to the runtime like a message box
    /// if that shows.
    fn read(&self, kind: ClipKind) -> Option<ClipItem>;
    /// Replace the content, and return the new change count.
    fn write(&self, items: Vec<ClipItem>) -> i64;
}

static HOST: OnceLock<Box<dyn HostClipboard>> = OnceLock::new();

/// Join the guest's clipboard with the Mac's, once per process.
pub fn set_host_clipboard(host: Box<dyn HostClipboard>) {
    drop(HOST.set(host));
}

pub(super) fn host() -> Option<&'static dyn HostClipboard> {
    HOST.get().map(Box::as_ref)
}

/// Every line end as `\r\n`, which Windows text on the clipboard uses.
pub(super) fn to_crlf(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\n', "\r\n")
}

/// Every line end as `\n`.
pub(super) fn to_lf(text: &str) -> String {
    text.replace("\r\n", "\n")
}

const FRAGMENT_START: &str = "<!--StartFragment-->";
const FRAGMENT_END: &str = "<!--EndFragment-->";

/// An HTML fragment in Windows' "HTML Format": a header that gives the byte
/// offsets of the page and of the fragment in it.
pub(super) fn to_cf_html(fragment: &str) -> Vec<u8> {
    let header = |html: usize, start: usize, end: usize, stop: usize| {
        format!(
            "Version:0.9\r\nStartHTML:{html:010}\r\nEndHTML:{stop:010}\r\n\
             StartFragment:{start:010}\r\nEndFragment:{end:010}\r\n"
        )
    };
    let before = format!("<html><body>\r\n{FRAGMENT_START}");
    let after = format!("{FRAGMENT_END}\r\n</body></html>");
    let html = header(0, 0, 0, 0).len();
    let start = html.saturating_add(before.len());
    let end = start.saturating_add(fragment.len());
    let stop = end.saturating_add(after.len());
    let mut bytes = header(html, start, end, stop).into_bytes();
    for part in [&before, fragment, &after] {
        bytes.extend_from_slice(part.as_bytes());
    }
    bytes.push(0);
    bytes
}

/// The fragment inside Windows' "HTML Format".
pub(super) fn from_cf_html(bytes: &[u8]) -> Option<String> {
    let offset = |name: &str| {
        let at = bytes
            .windows(name.len())
            .position(|w| w == name.as_bytes())?;
        let digits = bytes.get(at.checked_add(name.len())?..)?;
        let end = digits.iter().position(|b| !b.is_ascii_digit())?;
        std::str::from_utf8(digits.get(..end)?).ok()?.parse().ok()
    };
    let start: usize = offset("StartFragment:")?;
    let end: usize = offset("EndFragment:")?;
    Some(String::from_utf8_lossy(bytes.get(start..end)?).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn html_survives_the_windows_header() {
        let fragment = "<b>é & co</b>";
        let block = to_cf_html(fragment);
        assert_eq!(from_cf_html(&block).as_deref(), Some(fragment));
        // The page's own offsets, which some programs use instead.
        let text = String::from_utf8_lossy(&block).into_owned();
        assert!(text.contains(&format!(
            "StartHTML:{:010}",
            text.find("<html>").unwrap_or(0)
        )));
        assert_eq!(from_cf_html(b"no header"), None);
        assert_eq!(from_cf_html(b"StartFragment:9\r\nEndFragment:3\r\n"), None);
    }

    #[test]
    fn line_ends_are_converted_once() {
        assert_eq!(to_crlf("a\nb\r\nc"), "a\r\nb\r\nc");
        assert_eq!(to_lf(&to_crlf("a\nb\nc")), "a\nb\nc");
    }
}
