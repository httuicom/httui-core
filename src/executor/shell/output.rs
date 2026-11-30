//! Collecting a process's output: bytes become text without splitting a
//! UTF-8 character across reads, secrets are masked before anything leaves
//! the executor, and each stream is capped so a chatty command can't grow
//! the result without bound.

use super::types::{ShellStream, SECRET_MASK};

/// Per-stream cap on kept output; the raw interleaved copy gets twice this.
pub const MAX_STREAM_BYTES: usize = 1024 * 1024;

/// Secrets shorter than this aren't masked: masking every `a` or `1` in
/// the output would hide more than it protects.
const MIN_SECRET_LEN: usize = 4;

/// Decodes a byte stream piece by piece, holding back an incomplete
/// trailing UTF-8 sequence until the next read completes it.
#[derive(Default)]
pub(crate) struct Utf8Decoder {
    pending: Vec<u8>,
}

impl Utf8Decoder {
    pub(crate) fn push(&mut self, bytes: &[u8]) -> String {
        self.pending.extend_from_slice(bytes);
        let valid_up_to = match std::str::from_utf8(&self.pending) {
            Ok(_) => self.pending.len(),
            // `error_len() == None`: the bytes so far are a valid prefix of
            // a character still arriving.
            Err(e) if e.error_len().is_none() => e.valid_up_to(),
            Err(_) => self.pending.len(),
        };
        let rest = self.pending.split_off(valid_up_to);
        let text = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending = rest;
        text
    }

    /// Whatever is still held back, decoded lossily.
    pub(crate) fn finish(&mut self) -> String {
        let text = String::from_utf8_lossy(&self.pending).into_owned();
        self.pending.clear();
        text
    }
}

/// Replace every secret value with [`SECRET_MASK`].
pub(crate) fn mask(text: &str, secrets: &[String]) -> String {
    secrets
        .iter()
        .filter(|s| s.len() >= MIN_SECRET_LEN)
        .fold(text.to_string(), |acc, s| {
            acc.replace(s.as_str(), SECRET_MASK)
        })
}

/// The output of one run, kept within the caps.
#[derive(Default)]
pub(crate) struct OutputBuffer {
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    pub(crate) raw: String,
    pub(crate) truncated: bool,
}

impl OutputBuffer {
    pub(crate) fn append(&mut self, stream: ShellStream, text: &str) {
        let target = match stream {
            ShellStream::Stdout => &mut self.stdout,
            ShellStream::Stderr => &mut self.stderr,
        };
        self.truncated |= push_capped(target, text, MAX_STREAM_BYTES);
        self.truncated |= push_capped(&mut self.raw, text, 2 * MAX_STREAM_BYTES);
    }

    /// Mask the whole text once more: a secret split across two reads
    /// slipped past the per-chunk mask.
    pub(crate) fn mask_all(&mut self, secrets: &[String]) {
        self.stdout = mask(&self.stdout, secrets);
        self.stderr = mask(&self.stderr, secrets);
        self.raw = mask(&self.raw, secrets);
    }
}

/// Append up to `cap` bytes in total, cut on a char boundary. `true` when
/// something was dropped.
fn push_capped(target: &mut String, text: &str, cap: usize) -> bool {
    let room = cap.saturating_sub(target.len());
    if text.len() <= room {
        target.push_str(text);
        return false;
    }
    let mut end = room;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    target.push_str(&text[..end]);
    true
}

/// `"json"` when stdout is a JSON object or array (or `requested` asks for
/// json and it parses), `"text"` otherwise. A bare number or string is
/// treated as text: `42` from `wc -l` isn't a document.
pub(crate) fn detect_format(stdout: &str, requested: Option<&str>) -> &'static str {
    if requested == Some("text") {
        return "text";
    }
    let trimmed = stdout.trim();
    let structured = trimmed.starts_with('{') || trimmed.starts_with('[');
    let parses = || serde_json::from_str::<serde_json::Value>(trimmed).is_ok();
    match requested {
        Some("json") if parses() => "json",
        _ if structured && parses() => "json",
        _ => "text",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_character_split_across_reads_comes_out_whole() {
        let mut d = Utf8Decoder::default();
        let bytes = "olá".as_bytes();
        assert_eq!(d.push(&bytes[..3]), "ol");
        assert_eq!(d.push(&bytes[3..]), "á");
        assert_eq!(
            d.push(&[0xff, b'x']),
            "\u{fffd}x",
            "invalid bytes don't stall"
        );
        assert_eq!(d.push(&[0xc3]), "");
        assert_eq!(d.finish(), "\u{fffd}");
    }

    #[test]
    fn secrets_are_masked_but_short_values_are_left_alone() {
        let secrets = vec!["s3cr3t-token".to_string(), "ab".to_string()];
        assert_eq!(
            mask("token=s3cr3t-token ab", &secrets),
            format!("token={SECRET_MASK} ab")
        );
    }

    #[test]
    fn streams_are_capped_on_a_char_boundary() {
        let mut target = "x".repeat(MAX_STREAM_BYTES - 1);
        assert!(push_capped(&mut target, "éa", MAX_STREAM_BYTES));
        assert_eq!(
            target.len(),
            MAX_STREAM_BYTES - 1,
            "é doesn't fit in 1 byte"
        );
        let mut buf = OutputBuffer::default();
        buf.append(ShellStream::Stdout, "out");
        buf.append(ShellStream::Stderr, "err");
        assert_eq!((buf.stdout.as_str(), buf.stderr.as_str()), ("out", "err"));
        assert_eq!(buf.raw, "outerr");
        assert!(!buf.truncated);
    }

    #[test]
    fn mask_all_catches_a_secret_split_across_chunks() {
        let mut buf = OutputBuffer::default();
        buf.append(ShellStream::Stdout, "key: s3cr");
        buf.append(ShellStream::Stdout, "3t-token");
        buf.mask_all(&["s3cr3t-token".to_string()]);
        assert_eq!(buf.stdout, format!("key: {SECRET_MASK}"));
        assert_eq!(buf.raw, format!("key: {SECRET_MASK}"));
    }

    #[test]
    fn json_is_detected_only_for_documents() {
        assert_eq!(detect_format("{\"a\": 1}\n", None), "json");
        assert_eq!(detect_format("[1, 2]", None), "json");
        assert_eq!(detect_format("42\n", None), "text");
        assert_eq!(detect_format("{not json", None), "text");
        assert_eq!(detect_format("42", Some("json")), "json");
        assert_eq!(detect_format("{\"a\": 1}", Some("text")), "text");
        assert_eq!(detect_format("plain", Some("json")), "text", "falls back");
    }
}
