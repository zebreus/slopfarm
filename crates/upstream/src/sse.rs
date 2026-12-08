//! Decoding of server-sent events as the WHATWG HTML standard specifies them.

use bytes::{Buf, BytesMut};

/// One dispatched event.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Event<'a> {
    /// The `event` field; empty for the default `message` type.
    pub(crate) event: &'a [u8],
    /// The `data` lines, joined with line feeds.
    pub(crate) data: &'a [u8],
}

/// Turns a byte stream into events. Feed it bytes as they arrive and take events
/// until it needs more input.
#[derive(Debug, Default)]
pub(crate) struct Decoder {
    buf: BytesMut,
    fields: Fields,
    /// How much of `buf` has no line ending, so a long line is searched once.
    scanned: usize,
    /// The last line ended with CR, so a leading LF belongs to that line ending.
    after_cr: bool,
    /// The byte order mark at the start of the stream was handled.
    started: bool,
    /// The fields belong to an event already returned.
    dispatched: bool,
}

#[derive(Debug, Default)]
struct Fields {
    event: Vec<u8>,
    data: Vec<u8>,
    has_data: bool,
}

const BOM: &[u8] = b"\xEF\xBB\xBF";

impl Decoder {
    /// Appends received bytes.
    pub(crate) fn feed(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(bytes);
    }

    /// The next complete event in the received bytes.
    pub(crate) fn next_event(&mut self) -> Option<Event<'_>> {
        self.reset_dispatched();
        if !self.started {
            if self.buf.len() < BOM.len() && BOM.starts_with(&self.buf) {
                return None;
            }
            if self.buf.starts_with(BOM) {
                self.buf.advance(BOM.len());
            }
            self.started = true;
        }
        loop {
            if self.after_cr && !self.buf.is_empty() {
                if self.buf[0] == b'\n' {
                    self.buf.advance(1);
                }
                self.after_cr = false;
            }
            let Some(at) = self.buf[self.scanned..].iter().position(|&b| b == b'\n' || b == b'\r') else {
                self.scanned = self.buf.len();
                return None;
            };
            let end = self.scanned + at;
            self.scanned = 0;
            let dispatch = self.fields.line(&self.buf[..end]);
            self.after_cr = self.buf[end] == b'\r';
            self.buf.advance(end + 1);
            if dispatch {
                return Some(self.dispatch());
            }
        }
    }

    /// Ends the input. An unterminated last line and an event without the closing
    /// blank line still count, so a truncated stream shows up as truncated data.
    pub(crate) fn finish(&mut self) -> Option<Event<'_>> {
        self.reset_dispatched();
        if !self.buf.is_empty() {
            let line = std::mem::take(&mut self.buf);
            self.fields.line(&line);
        }
        self.fields.has_data.then(|| self.dispatch())
    }

    fn dispatch(&mut self) -> Event<'_> {
        self.dispatched = true;
        Event {
            event: &self.fields.event,
            data: &self.fields.data,
        }
    }

    fn reset_dispatched(&mut self) {
        if std::mem::take(&mut self.dispatched) {
            self.fields.event.clear();
            self.fields.data.clear();
            self.fields.has_data = false;
        }
    }
}

impl Fields {
    /// Processes one line; true if it completes an event.
    fn line(&mut self, line: &[u8]) -> bool {
        if line.is_empty() {
            if !self.has_data {
                self.event.clear();
            }
            return self.has_data;
        }
        let (name, value) = match line.iter().position(|&b| b == b':') {
            Some(0) => return false,
            Some(colon) => {
                let value = &line[colon + 1..];
                (&line[..colon], value.strip_prefix(b" ").unwrap_or(value))
            }
            None => (line, &b""[..]),
        };
        match name {
            b"data" => {
                if self.has_data {
                    self.data.push(b'\n');
                }
                self.data.extend_from_slice(value);
                self.has_data = true;
            }
            b"event" => {
                self.event.clear();
                self.event.extend_from_slice(value);
            }
            // `id` and `retry` only matter for reconnecting, which a response stream never does.
            _ => {}
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Decodes `input` fed in pieces of `step` bytes.
    fn decode(input: &[u8], step: usize) -> Vec<(String, String)> {
        let mut decoder = Decoder::default();
        let mut events = Vec::new();
        let text = |b: &[u8]| String::from_utf8(b.to_vec()).unwrap();
        for piece in input.chunks(step) {
            decoder.feed(piece);
            while let Some(e) = decoder.next_event() {
                events.push((text(e.event), text(e.data)));
            }
        }
        if let Some(e) = decoder.finish() {
            events.push((text(e.event), text(e.data)));
        }
        events
    }

    fn assert_decodes(input: &[u8], expected: &[(&str, &str)]) {
        let expected: Vec<_> = expected.iter().map(|(e, d)| (e.to_string(), d.to_string())).collect();
        for step in 1..=input.len().max(1) {
            assert_eq!(decode(input, step), expected, "fed in pieces of {step} bytes");
        }
    }

    #[test]
    fn data_lines() {
        assert_decodes(b"data: a\n\ndata:b\n\n", &[("", "a"), ("", "b")]);
    }

    #[test]
    fn line_endings() {
        assert_decodes(
            b"data: a\r\n\r\ndata: b\r\rdata: c\n\n",
            &[("", "a"), ("", "b"), ("", "c")],
        );
    }

    #[test]
    fn multi_line_data_and_event_type() {
        assert_decodes(
            b"event: error\ndata: {\"x\":\ndata: 1}\n\ndata: y\n\n",
            &[("error", "{\"x\":\n1}"), ("", "y")],
        );
    }

    #[test]
    fn comments_and_unknown_fields() {
        assert_decodes(
            b": OPENROUTER PROCESSING\n\nid: 7\nretry: 10\nfoo\ndata: a\n\n",
            &[("", "a")],
        );
    }

    #[test]
    fn spaces_and_empty_values() {
        assert_decodes(
            b"data:  two spaces\n\ndata\n\ndata:\n\n",
            &[("", " two spaces"), ("", ""), ("", "")],
        );
    }

    #[test]
    fn event_type_without_data_is_dropped() {
        assert_decodes(b"event: ping\n\ndata: a\n\n", &[("", "a")]);
    }

    #[test]
    fn byte_order_mark() {
        assert_decodes(b"\xEF\xBB\xBFdata: a\n\n", &[("", "a")]);
    }

    #[test]
    fn truncated_input_still_counts() {
        assert_decodes(b"data: a\n\ndata: {\"trunc", &[("", "a"), ("", "{\"trunc")]);
        assert_decodes(b"data: a\n", &[("", "a")]);
        assert_decodes(b"", &[]);
    }
}
