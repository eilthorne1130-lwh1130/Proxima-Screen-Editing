//! Low-level framed JSON-line IPC helpers.

use crate::protocol::{ApiError, ClientMessage, MAX_IPC_LINE};
use std::io::{BufRead, Write};

#[derive(Debug)]
pub enum LineRead {
    Line(String),
    Eof,
    TooLong,
    InvalidUtf8,
    Io(std::io::Error),
}

/// Read one `\n`-terminated line while capping memory at `max` bytes (the
/// terminator counts toward `max`). If a line exceeds the cap, its remainder
/// is drained through the newline and `TooLong` is returned so the connection
/// can be closed cleanly. Callers that keep reading after `TooLong` resume at
/// the next line.
pub fn read_line_limited<R: BufRead>(reader: &mut R, max: usize) -> LineRead {
    let mut buf: Vec<u8> = Vec::new();
    let mut too_long = false;
    let mut saw_any = false;

    loop {
        let available = match reader.fill_buf() {
            Ok([]) => {
                if !saw_any && !too_long {
                    return LineRead::Eof;
                }
                break;
            }
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return LineRead::Io(e),
        };
        saw_any = true;
        let (take, done) = match available.iter().position(|&b| b == b'\n') {
            Some(i) => (i + 1, true),
            None => (available.len(), false),
        };
        if !too_long {
            let room = max.saturating_sub(buf.len());
            if take > room {
                buf.extend_from_slice(&available[..room.min(take)]);
                too_long = true;
            } else {
                buf.extend_from_slice(&available[..take]);
            }
        }
        reader.consume(take);
        if done {
            break;
        }
    }

    if too_long {
        return LineRead::TooLong;
    }
    if buf.last() == Some(&b'\n') {
        buf.pop();
    }
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    match String::from_utf8(buf) {
        Ok(s) => LineRead::Line(s),
        Err(_) => LineRead::InvalidUtf8,
    }
}

/// Parse a client line strictly as a protocol message.
pub fn parse_client_line(line: &str) -> Result<ClientMessage, ApiError> {
    if line.len() > MAX_IPC_LINE {
        return Err(ApiError {
            code: "line_too_long".to_owned(),
            message: "消息超过大小上限".to_owned(),
        });
    }
    serde_json::from_str::<ClientMessage>(line).map_err(|_| ApiError {
        code: "bad_request".to_owned(),
        message: "无法解析请求消息".to_owned(),
    })
}

/// Serialize one server message as a single JSON line.
pub fn encode_server_line<W: Write>(
    writer: &mut W,
    msg: &crate::protocol::ServerMessage,
) -> std::io::Result<()> {
    let mut bytes = serde_json::to_vec(msg)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    bytes.push(b'\n');
    writer.write_all(&bytes)?;
    writer.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ServerMessage;
    use std::io::{Cursor, Read};

    #[test]
    fn reads_lines_and_eof() {
        let mut r = Cursor::new(b"one\ntwo\r\n".to_vec());
        assert!(matches!(read_line_limited(&mut r, 64), LineRead::Line(s) if s == "one"));
        assert!(matches!(read_line_limited(&mut r, 64), LineRead::Line(s) if s == "two"));
        assert!(matches!(read_line_limited(&mut r, 64), LineRead::Eof));
    }

    #[test]
    fn rejects_oversized_line_and_recovers_next_line() {
        let mut r = Cursor::new(b"0123456789\nok\n".to_vec());
        assert!(matches!(read_line_limited(&mut r, 5), LineRead::TooLong));
        assert!(matches!(read_line_limited(&mut r, 5), LineRead::Line(s) if s == "ok"));
    }

    #[test]
    fn rejects_invalid_utf8() {
        let mut r = Cursor::new(vec![0xff, 0xfe, b'\n']);
        assert!(matches!(
            read_line_limited(&mut r, 64),
            LineRead::InvalidUtf8
        ));
    }

    #[test]
    fn parses_hello() {
        let line = r#"{"type":"hello","id":0,"role":"ui","token":"abc","version":1,"pid":null}"#;
        let msg = parse_client_line(line).expect("parse");
        assert!(matches!(
            msg,
            ClientMessage::Hello {
                role: crate::protocol::ClientRole::Ui,
                ..
            }
        ));
    }

    #[test]
    fn enforces_exact_max_boundary_including_terminator() {
        // 4 content bytes + newline fits in max=5.
        let mut r = Cursor::new(b"abcd\nnext\n".to_vec());
        assert!(matches!(read_line_limited(&mut r, 5), LineRead::Line(s) if s == "abcd"));
        assert!(matches!(read_line_limited(&mut r, 5), LineRead::Line(s) if s == "next"));
        // 5 content bytes + newline is one byte over the cap.
        let mut r = Cursor::new(b"abcde\nnext\n".to_vec());
        assert!(matches!(read_line_limited(&mut r, 5), LineRead::TooLong));
        assert!(matches!(read_line_limited(&mut r, 5), LineRead::Line(s) if s == "next"));
    }

    #[test]
    fn unterminated_line_at_eof_is_returned_up_to_cap() {
        let mut r = Cursor::new(b"abcde".to_vec());
        assert!(matches!(read_line_limited(&mut r, 5), LineRead::Line(s) if s == "abcde"));
        assert!(matches!(read_line_limited(&mut r, 5), LineRead::Eof));

        let mut r = Cursor::new(b"abcdef".to_vec());
        assert!(matches!(read_line_limited(&mut r, 5), LineRead::TooLong));
        assert!(matches!(read_line_limited(&mut r, 5), LineRead::Eof));
    }

    #[test]
    fn handles_crlf_empty_lines_and_zero_cap() {
        let mut r = Cursor::new(b"\r\n\r\nab\r\n".to_vec());
        assert!(matches!(read_line_limited(&mut r, 16), LineRead::Line(s) if s.is_empty()));
        assert!(matches!(read_line_limited(&mut r, 16), LineRead::Line(s) if s.is_empty()));
        assert!(matches!(read_line_limited(&mut r, 16), LineRead::Line(s) if s == "ab"));

        let mut r = Cursor::new(b"\n".to_vec());
        assert!(matches!(read_line_limited(&mut r, 0), LineRead::TooLong));
        let mut r = Cursor::new(Vec::new());
        assert!(matches!(read_line_limited(&mut r, 0), LineRead::Eof));
    }

    /// A tiny-chunk BufRead to exercise the incremental fill_buf path.
    struct Chunked<'a> {
        data: &'a [u8],
        chunk: usize,
    }

    impl Read for Chunked<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.data.len().min(buf.len()).min(self.chunk);
            buf[..n].copy_from_slice(&self.data[..n]);
            self.data = &self.data[n..];
            Ok(n)
        }
    }

    impl BufRead for Chunked<'_> {
        fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
            let n = self.data.len().min(self.chunk);
            Ok(&self.data[..n])
        }
        fn consume(&mut self, amt: usize) {
            let n = amt.min(self.data.len());
            self.data = &self.data[n..];
        }
    }

    #[test]
    fn chunked_stream_drains_oversized_line_and_resyncs() {
        let data = b"0123456789abcdefghij\nok\r\n";
        let mut r = Chunked { data, chunk: 3 };
        assert!(matches!(read_line_limited(&mut r, 8), LineRead::TooLong));
        assert!(matches!(read_line_limited(&mut r, 8), LineRead::Line(s) if s == "ok"));
        assert!(matches!(read_line_limited(&mut r, 8), LineRead::Eof));
    }

    #[test]
    fn oversized_invalid_utf8_and_unknown_messages_are_errors() {
        let huge = "x".repeat(MAX_IPC_LINE + 1);
        let err = parse_client_line(&huge).expect_err("oversized");
        assert_eq!(err.code, "line_too_long");
        let err = parse_client_line("{not json").expect_err("bad json");
        assert_eq!(err.code, "bad_request");
        let err = parse_client_line(r#"{"type":"future_command","id":1}"#).expect_err("unknown");
        assert_eq!(err.code, "bad_request");

        let mut r = Cursor::new("1234\n".as_bytes().to_vec());
        assert!(matches!(read_line_limited(&mut r, 4), LineRead::TooLong));
        let mut r = Cursor::new("1234\n".as_bytes().to_vec());
        assert!(matches!(read_line_limited(&mut r, 5), LineRead::Line(s) if s == "1234"));
    }

    #[test]
    fn server_line_encoding_is_single_newline_terminated_json() {
        let mut out = Vec::new();
        let msg = ServerMessage::ack_err(7, "bad_request", "坏消息\n第二行");
        encode_server_line(&mut out, &msg).expect("encode");
        assert_eq!(out.last(), Some(&b'\n'));
        assert_eq!(out.iter().filter(|&&b| b == b'\n').count(), 1);
        let decoded: ServerMessage = serde_json::from_slice(&out[..out.len() - 1]).expect("decode");
        assert_eq!(decoded, msg);
    }
}
