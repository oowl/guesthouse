//! The guest's end of the shared clipboard. It runs in the user's session, as only a program there has
//! the user's clipboard, for as long as a viewer shares it. The agent asks for the text or sets it, one
//! line a connection, each time for the host.

use super::{read_key, serve};
use guesthouse_basics::text::{base64_decode, base64_encode};
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

#[cfg(test)]
mod tests;
mod windows;

const PORT: u16 = 8766;
/// The longest request: text to set, in Base64.
const LONGEST_REQUEST: usize = 4 << 20;
/// How long a whole connection may take. The one who asks waits 8 seconds.
const CONNECTION_TIME: Duration = Duration::from_secs(5);

pub fn run() -> i32 {
    let Some(key) = read_key() else { return 1 };
    serve(SocketAddr::from((Ipv4Addr::LOCALHOST, PORT)), &key, CONNECTION_TIME, |link| {
        let said = link.read_line(LONGEST_REQUEST).and_then(|line| answer(&line, &mut windows::Clipboard));
        if let Some(said) = said {
            link.send(&said);
        }
    })
}
/// The clipboard's text, as Windows Forms' Clipboard reads and writes it.
pub trait Text {
    /// The text, empty when there is none; None when another program has the clipboard open.
    fn get(&mut self) -> Option<String>;
    /// Whether the text was set: not when another program has the clipboard open.
    fn set(&mut self, text: &str) -> bool;
}

/// `get` asks for the text, and anything else is a text to set; both ways it is in Base64. No text's
/// Base64 is `get`, as that has four letters or eight. `None` is for a request that makes no sense, or
/// a clipboard another program has open: the caller sees the close and asks again when it likes.
pub fn answer(request: &str, clipboard: &mut impl Text) -> Option<String> {
    if request.eq_ignore_ascii_case("get") {
        return clipboard.get().map(|text| base64_encode(text.as_bytes()));
    }
    let bytes = from_base64(request).filter(|bytes| !bytes.is_empty())?;
    clipboard.set(&String::from_utf8_lossy(&bytes)).then(|| "set".to_owned())
}
/// Base64 as .NET's Convert.FromBase64String reads it: blanks anywhere are passed over, and what is
/// left is whole groups of four, with at most two `=` at the end.
pub fn from_base64(text: &str) -> Option<Vec<u8>> {
    let letters: String = text.chars().filter(|c| !matches!(c, ' ' | '\t' | '\r' | '\n')).collect();
    let data = letters.trim_end_matches('=');
    let padding = letters.len() - data.len();
    if !letters.len().is_multiple_of(4) || padding > 2 || data.contains('=') {
        return None;
    }
    base64_decode(data)
}
