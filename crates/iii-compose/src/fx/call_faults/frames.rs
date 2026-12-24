// Copyright Motia LLC and/or licensed to Motia LLC under one or more
// contributor license agreements. Licensed under the Elastic License 2.0;
// you may not use this file except in compliance with the Elastic License 2.0.
// This software is patent protected. We welcome discussions - reach out at team@iii.dev
// See LICENSE and PATENTS files for details.

//! The frames of a WebSocket (RFC 6455), as they came: a frame that goes on keeps each byte of it,
//! its mask and its parts too.

use std::io;

use tokio::io::{AsyncRead, AsyncReadExt};

/// More than the largest message that an engine takes.
pub const MESSAGE_MAX: usize = 128 << 20;

const CONTINUATION: u8 = 0;
const TEXT: u8 = 1;
/// The first opcode of a control frame.
const CONTROL: u8 = 8;

/// One frame. `raw` has all of it, from its header.
#[derive(Debug)]
pub struct Frame {
    pub raw: Vec<u8>,
    first: u8,
    /// Where the payload starts in `raw`, after the mask.
    payload: usize,
    mask: Option<[u8; 4]>,
}

impl Frame {
    /// None: the connection ended between two frames. An error of the kind `InvalidData`: a frame
    /// that nobody can read.
    pub async fn read(from: &mut (impl AsyncRead + Unpin)) -> io::Result<Option<Frame>> {
        let mut raw = vec![0; 2];
        if from.read(&mut raw[..1]).await? == 0 {
            return Ok(None);
        }
        from.read_exact(&mut raw[1..]).await?;
        let more = match raw[1] & 0x7f {
            126 => 2,
            127 => 8,
            _ => 0,
        };
        let masked = raw[1] & 0x80 != 0;
        let payload = 2 + more + if masked { 4 } else { 0 };
        raw.resize(payload, 0);
        from.read_exact(&mut raw[2..]).await?;
        let long = raw[2..2 + more]
            .iter()
            .fold(0_u64, |length, byte| length << 8 | u64::from(*byte));
        let length = match more {
            0 => usize::from(raw[1] & 0x7f),
            _ => usize::try_from(long).unwrap_or(usize::MAX),
        };
        if length > MESSAGE_MAX {
            let why = "a frame is too long";
            return Err(io::Error::new(io::ErrorKind::InvalidData, why));
        }
        let mask = masked.then(|| [0, 1, 2, 3].map(|n| raw[2 + more + n]));
        raw.resize(payload + length, 0);
        from.read_exact(&mut raw[payload..]).await?;
        Ok(Some(Frame {
            first: raw[0],
            raw,
            payload,
            mask,
        }))
    }

    /// A text message in one frame. A client sends each frame with a mask.
    pub fn text(text: &str, mask: Option<[u8; 4]>) -> Frame {
        let first = 0x80 | TEXT;
        let bit = if mask.is_some() { 0x80 } else { 0 };
        let mut raw = vec![first];
        match text.len() {
            length @ 0..126 => raw.push(bit | length as u8),
            length @ 126..0x1_0000 => {
                raw.push(bit | 126);
                raw.extend((length as u16).to_be_bytes());
            }
            length => {
                raw.push(bit | 127);
                raw.extend((length as u64).to_be_bytes());
            }
        }
        raw.extend(mask.iter().flatten());
        let payload = raw.len();
        raw.extend(text.as_bytes());
        let mut frame = Frame {
            raw,
            first,
            payload,
            mask,
        };
        frame.turn();
        frame
    }

    /// The end of its message.
    pub fn is_last(&self) -> bool {
        self.first & 0x80 != 0
    }

    /// A ping, a pong or a close: it can come between the frames of a message.
    pub fn is_control(&self) -> bool {
        self.opcode() >= CONTROL
    }

    /// The first frame of a text message.
    pub fn starts_text(&self) -> bool {
        self.opcode() == TEXT
    }

    pub fn goes_on(&self) -> bool {
        self.opcode() == CONTINUATION
    }

    /// It has a bit of an extension: its payload is not the one of the message.
    pub fn is_extended(&self) -> bool {
        self.first & 0x70 != 0
    }

    fn opcode(&self) -> u8 {
        self.first & 0x0f
    }

    /// Adds its payload, with no mask, to `message`.
    pub fn add_to(&self, message: &mut Vec<u8>) {
        let mask = self.mask.unwrap_or_default();
        let bytes = self.raw[self.payload..].iter().zip(mask.iter().cycle());
        message.extend(bytes.map(|(byte, mask)| byte ^ mask));
    }

    /// Puts the mask on its payload.
    fn turn(&mut self) {
        let mask = self.mask.unwrap_or_default();
        let bytes = self.raw[self.payload..].iter_mut();
        for (byte, mask) in bytes.zip(mask.iter().cycle()) {
            *byte ^= mask;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn one(mut bytes: &[u8]) -> io::Result<Option<Frame>> {
        let frame = Frame::read(&mut bytes).await?;
        assert!(bytes.is_empty(), "{bytes:?}");
        Ok(frame)
    }

    /// The examples of RFC 6455, section 5.7.
    #[tokio::test]
    async fn each_frame_keeps_its_bytes() {
        let masked = [
            0x81, 0x85, 0x37, 0xfa, 0x21, 0x3d, 0x7f, 0x9f, 0x4d, 0x51, 0x58,
        ];
        for (bytes, text, last) in [
            (
                &[0x81, 0x05, 0x48, 0x65, 0x6c, 0x6c, 0x6f][..],
                "Hello",
                true,
            ),
            (&masked[..], "Hello", true),
            (&[0x01, 0x03, 0x48, 0x65, 0x6c][..], "Hel", false),
        ] {
            let frame = one(bytes).await.expect("a frame").expect("a frame");
            assert_eq!(frame.raw, bytes);
            assert!(frame.starts_text() && !frame.is_control() && !frame.is_extended());
            assert_eq!(frame.is_last(), last);
            let mut message = Vec::new();
            frame.add_to(&mut message);
            assert_eq!(message, text.as_bytes());
        }
        let ping = one(&[0x89, 0x00]).await.expect("a frame").expect("a frame");
        assert!(ping.is_control() && ping.is_last());
        let packed = one(&[0xc1, 0x01, 0x00]).await.expect("a frame");
        assert!(packed.expect("a frame").is_extended());
    }

    #[tokio::test]
    async fn a_message_of_each_length_comes_back() {
        for length in [0, 1, 125, 126, 127, 0xffff, 0x1_0000, 0x1_0001] {
            for mask in [None, Some([1, 2, 3, 250])] {
                let text = "x".repeat(length);
                let frame = Frame::text(&text, mask);
                let read = one(&frame.raw).await.expect("a frame").expect("a frame");
                assert_eq!(read.raw, frame.raw);
                let mut message = Vec::new();
                read.add_to(&mut message);
                assert_eq!(message, text.as_bytes(), "{length}");
            }
        }
    }

    #[tokio::test]
    async fn a_part_of_a_frame_is_an_error() {
        assert!(one(&[]).await.expect("the end").is_none());
        one(&[0x81]).await.expect_err("no length");
        one(&[0x81, 0x05, 0x48]).await.expect_err("no payload");
        let long = [0x81, 127, 0xff, 0, 0, 0, 0, 0, 0, 0];
        let error = one(&long).await.expect_err("too long");
        assert_eq!(error.to_string(), "a frame is too long");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }
}
