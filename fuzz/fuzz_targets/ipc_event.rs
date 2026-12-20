#![no_main]

use std::io::{self, BufRead, Cursor, Read};
use std::path::PathBuf;

use libfuzzer_sys::fuzz_target;
use proxima_screen_editing::ipc::{parse_client_line, read_line_limited, LineRead};
use proxima_screen_editing::protocol::{
    ClientMessage, RectSpec, ServerMessage, SessionView, StatusInfo, StrokeSpec, MAX_IPC_LINE,
};
use proxima_screen_editing::watcher::{parse_event_line, ParsedEvent};
use serde_json::Value;

/// A `BufRead` that hands out tiny chunks and occasionally reports `Interrupted`
/// so boundary conditions of `read_line_limited` are exercised.
struct ChunkReader<'a> {
    data: &'a [u8],
    pos: usize,
    chunk: usize,
    interrupt_every: usize,
    calls: usize,
}

impl<'a> ChunkReader<'a> {
    fn new(data: &'a [u8], chunk: usize, interrupt_every: usize) -> Self {
        Self {
            data,
            pos: 0,
            chunk: chunk.max(1),
            interrupt_every,
            calls: 0,
        }
    }
}

impl Read for ChunkReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let available = self.fill_buf()?;
        let n = available.len().min(buf.len());
        buf[..n].copy_from_slice(&available[..n]);
        self.consume(n);
        Ok(n)
    }
}

impl BufRead for ChunkReader<'_> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        self.calls = self.calls.wrapping_add(1);
        if self.interrupt_every != 0 && self.calls % self.interrupt_every == 0 {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "eintr"));
        }
        let end = self.pos.saturating_add(self.chunk).min(self.data.len());
        Ok(&self.data[self.pos..end])
    }

    fn consume(&mut self, amt: usize) {
        self.pos = self.pos.saturating_add(amt).min(self.data.len());
    }
}

fn expected_event(line: &str) -> ParsedEvent {
    match serde_json::from_str::<Value>(line) {
        Err(_) => ParsedEvent::Malformed,
        Ok(Value::Object(map)) => match map.get("ScreenshotCaptured") {
            None => ParsedEvent::Ignored,
            Some(payload) => {
                let path = payload
                    .as_object()
                    .and_then(|inner| inner.get("path"))
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .map(PathBuf::from);
                ParsedEvent::Screenshot(path)
            }
        },
        Ok(_) => ParsedEvent::Malformed,
    }
}

fn drive_reader<R: BufRead>(reader: &mut R, max: usize, data_len: usize) {
    // Read lines until EOF; every call must make progress and terminate.
    let mut lines = 0usize;
    loop {
        let before = reader.fill_buf().map(|b| b.len()).unwrap_or(0);
        match read_line_limited(reader, max) {
            LineRead::Eof => break,
            LineRead::Line(s) => {
                assert!(!s.contains('\n'), "line kept its newline: {:?}", s);
                assert!(s.len() <= max, "line {} exceeded cap {}", s.len(), max);
                lines += 1;
            }
            LineRead::TooLong => {
                // A too-long line must consume at least something or reach a
                // newline; cap iterations defensively.
                lines += 1;
            }
            LineRead::InvalidUtf8 => {
                lines += 1;
            }
            LineRead::Io(_) => panic!("unexpected I/O error from in-memory reader"),
        }
        assert!(
            lines <= data_len.saturating_add(2),
            "reader made no progress"
        );
        let _ = before;
    }
}

fn check_readers(data: &[u8], max: usize) {
    let mut cursor = Cursor::new(data);
    drive_reader(&mut cursor, max, data.len());
    assert_eq!(
        cursor.position() as usize,
        data.len(),
        "cursor did not consume all input"
    );

    // Tiny chunk sizes with optional synthetic EINTR.
    for chunk in [1usize, 2, 3, 5, 17] {
        let interrupts = if chunk == 1 { 0 } else { 3 };
        let mut reader = ChunkReader::new(data, chunk, interrupts);
        drive_reader(&mut reader, max, data.len());
        assert_eq!(
            reader.pos,
            data.len(),
            "chunked reader did not consume all input"
        );
    }

    // Unterminated last line must still be returned at EOF for small inputs.
    if !data.is_empty() && data.len() <= max && !data.contains(&b'\n') {
        let mut cursor = Cursor::new(data);
        match read_line_limited(&mut cursor, max) {
            LineRead::Line(s) => {
                // A lone trailing CR at EOF is also stripped by the reader.
                let expected = if data.last() == Some(&b'\r') {
                    &data[..data.len() - 1]
                } else {
                    data
                };
                assert_eq!(s.as_bytes(), expected);
            }
            LineRead::InvalidUtf8 => assert!(std::str::from_utf8(data).is_err()),
            other => panic!("unexpected result for unterminated line: {other:?}"),
        }
        assert!(matches!(read_line_limited(&mut cursor, max), LineRead::Eof));
    }
}

fn check_json<T>(text: &str)
where
    T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
{
    if let Ok(parsed) = serde_json::from_str::<T>(text) {
        let encoded = serde_json::to_string(&parsed).expect("serialize parsed value");
        let reparsed = serde_json::from_str::<T>(&encoded).expect("reparse serialized value");
        assert_eq!(parsed, reparsed, "JSON roundtrip changed the value");
    }
}

fn check_ipc(line: &str) {
    match parse_client_line(line) {
        Ok(msg) => {
            // Every accepted message must serialize to a single line and parse
            // back identically.
            let encoded = serde_json::to_string(&msg).expect("serialize ClientMessage");
            let reparsed = parse_client_line(&encoded).expect("reparse serialized ClientMessage");
            assert_eq!(msg, reparsed, "ClientMessage roundtrip mismatch");

            let line_bytes = proxima_screen_editing::protocol::encode_line(&msg).unwrap();
            assert_eq!(line_bytes.last(), Some(&b'\n'));
            let mut reader = Cursor::new(line_bytes.clone());
            match read_line_limited(&mut reader, MAX_IPC_LINE) {
                LineRead::Line(s) => {
                    assert_eq!(s, encoded);
                    assert!(matches!(parse_client_line(&s), Ok(m) if m == msg));
                }
                LineRead::InvalidUtf8 => panic!("own serialized line was not UTF-8"),
                other => {
                    // Only possible if the serialized line exactly exceeds the
                    // reader's cap (which counts the newline).
                    assert!(
                        line_bytes.len() > MAX_IPC_LINE,
                        "own line ({}) rejected by reader: {other:?}",
                        line_bytes.len()
                    );
                }
            }

            // Exercise spec conversion validity for stroke/crop messages.
            if let ClientMessage::Stroke { stroke, .. } = &msg {
                if let Ok(color) = proxima_core::RgbColor::parse_hex(&stroke.color) {
                    let s = proxima_core::Stroke {
                        color,
                        width: stroke.width,
                        points: stroke
                            .points
                            .iter()
                            .map(|p| proxima_core::StrokePoint { x: p.x, y: p.y })
                            .collect(),
                    };
                    let _ = s.validate(&proxima_core::Limits::default());
                }
            }
            if let ClientMessage::SetCrop { rect, .. } = &msg {
                let _ = proxima_core::normalize_crop(
                    proxima_core::RectI {
                        x: rect.x,
                        y: rect.y,
                        w: rect.w,
                        h: rect.h,
                    },
                    1920,
                    1080,
                );
            }
        }
        Err(err) => {
            assert_eq!(err.code, "bad_request");
            assert!(!err.message.is_empty());
        }
    }
}

fuzz_target!(|data: &[u8]| {
    if data.len() > 16 * 1024 {
        return;
    }
    let lossy = String::from_utf8_lossy(data);
    let text = lossy.as_ref();

    // 1. IPC client-line parsing and serialization roundtrip.
    check_ipc(text);
    if let Ok(valid) = std::str::from_utf8(data) {
        check_ipc(valid);
        // Server-side JSON shapes should deserialize/serialize consistently.
        check_json::<ClientMessage>(valid);
        check_json::<ServerMessage>(valid);
        check_json::<StrokeSpec>(valid);
        check_json::<RectSpec>(valid);
        check_json::<StatusInfo>(valid);
        check_json::<SessionView>(valid);
    }

    // 2. Limited line reader over Cursor and chunked/EINTR readers.
    let derived_max = data
        .first()
        .map(|b| usize::from(*b) * 4)
        .unwrap_or(0)
        .min(data.len().saturating_add(2));
    for max in [
        0usize,
        1,
        2,
        4,
        derived_max,
        data.len(),
        data.len().saturating_add(1),
    ] {
        check_readers(data, max);
    }

    // 3. Niri event line parsing must match the documented classification.
    let parsed = parse_event_line(text);
    assert_eq!(
        parsed,
        expected_event(text),
        "event classification mismatch"
    );
    if let Ok(valid) = std::str::from_utf8(data) {
        let parsed = parse_event_line(valid);
        assert_eq!(
            parsed,
            expected_event(valid),
            "event classification mismatch"
        );
        if let ParsedEvent::Screenshot(Some(path)) = parsed {
            assert!(!path.as_os_str().is_empty());
        }
    }
});
