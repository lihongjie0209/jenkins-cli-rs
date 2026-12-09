//! Jenkins PlainCLIProtocol, including Java DataOutputStream modified UTF-8.

use anyhow::{Result, bail, ensure};
use tokio::io::{AsyncRead, AsyncReadExt};

pub const ARG: u8 = 0;
pub const LOCALE: u8 = 1;
pub const ENCODING: u8 = 2;
pub const START: u8 = 3;
pub const EXIT: u8 = 4;
pub const STDIN: u8 = 5;
pub const END_STDIN: u8 = 6;
pub const STDOUT: u8 = 7;
pub const STDERR: u8 = 8;
pub const MAX_FRAME: usize = 16 * 1024 * 1024;

pub fn text(op: u8, value: &str) -> Result<Vec<u8>> {
    let mut payload = Vec::with_capacity(value.len());
    // Java encodes UTF-16 code units, not Unicode scalar values (not standard UTF-8).
    for unit in value.encode_utf16() {
        match unit {
            1..=0x7f => payload.push(unit as u8),
            0..=0x7ff => {
                payload.push(0xc0 | (unit >> 6) as u8);
                payload.push(0x80 | (unit & 0x3f) as u8);
            }
            _ => {
                payload.push(0xe0 | (unit >> 12) as u8);
                payload.push(0x80 | ((unit >> 6) & 0x3f) as u8);
                payload.push(0x80 | (unit & 0x3f) as u8);
            }
        }
    }
    let length = u16::try_from(payload.len())
        .map_err(|_| anyhow::anyhow!("argument exceeds Java writeUTF's 65535-byte limit"))?;
    let mut frame = vec![op];
    frame.extend_from_slice(&length.to_be_bytes());
    frame.extend_from_slice(&payload);
    Ok(frame)
}

pub fn data(op: u8, payload: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(payload.len() + 1);
    frame.push(op);
    frame.extend_from_slice(payload);
    frame
}

pub fn startup(args: &[String], locale: &str, encoding: &str) -> Result<Vec<Vec<u8>>> {
    // Validate every argument before sending any: Jenkins can run buffered arguments
    // on connection close even if START was never received.
    let mut frames = args
        .iter()
        .map(|arg| text(ARG, arg))
        .collect::<Result<Vec<_>>>()?;
    frames.push(text(ENCODING, encoding)?);
    frames.push(text(LOCALE, locale)?);
    frames.push(vec![START]);
    Ok(frames)
}

pub fn http_frame(frame: &[u8]) -> Result<Vec<u8>> {
    ensure!(!frame.is_empty(), "empty protocol frame");
    let length = i32::try_from(frame.len() - 1)?;
    let mut bytes = Vec::with_capacity(frame.len() + 4);
    bytes.extend_from_slice(&length.to_be_bytes());
    bytes.extend_from_slice(frame);
    Ok(bytes)
}

pub async fn read_http_frame<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Vec<u8>> {
    let length = reader.read_i32().await?;
    ensure!(length >= 0, "negative protocol frame length");
    let length = length as usize + 1;
    ensure!(length <= MAX_FRAME, "protocol frame exceeds size limit");
    let mut frame = vec![0; length];
    reader.read_exact(&mut frame).await?;
    Ok(frame)
}

pub enum Output<'a> {
    Stdout(&'a [u8]),
    Stderr(&'a [u8]),
    Exit(i32),
    Unknown,
}

pub fn output(frame: &[u8]) -> Result<Output<'_>> {
    let Some((&op, payload)) = frame.split_first() else {
        bail!("empty protocol frame");
    };
    match op {
        STDOUT => Ok(Output::Stdout(payload)),
        STDERR => Ok(Output::Stderr(payload)),
        EXIT => {
            let bytes: [u8; 4] = payload
                .try_into()
                .map_err(|_| anyhow::anyhow!("EXIT payload must contain exactly four bytes"))?;
            Ok(Output::Exit(i32::from_be_bytes(bytes)))
        }
        9..=127 => Ok(Output::Unknown), // Match upstream's forward-compatible opcode handling.
        _ => bail!("unexpected server opcode {op}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_matches_java_modified_utf8_for_nul_and_supplementary_characters() {
        assert_eq!(
            text(ARG, "A\0中😀").unwrap(),
            [
                0, 0, 12, 65, 0xc0, 0x80, 0xe4, 0xb8, 0xad, 0xed, 0xa0, 0xbd, 0xed, 0xb8, 0x80
            ]
        );
    }

    #[test]
    fn text_rejects_values_exceeding_java_limit() {
        assert!(text(ARG, &"x".repeat(65536)).is_err());
    }

    #[test]
    fn startup_rejects_invalid_later_argument_before_producing_frames() {
        assert!(
            startup(
                &["build".into(), "valid-job".into(), "x".repeat(65536)],
                "en_US",
                "UTF-8"
            )
            .is_err()
        );
    }

    #[test]
    fn http_length_excludes_opcode() {
        assert_eq!(
            http_frame(&[STDIN, 1, 2]).unwrap(),
            [0, 0, 0, 2, STDIN, 1, 2]
        );
    }

    #[tokio::test]
    async fn rejects_negative_http_frame_lengths() {
        assert!(
            read_http_frame(&mut &b"\xff\xff\xff\xff"[..])
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn rejects_truncated_http_frames() {
        assert!(read_http_frame(&mut &b"\0\0\0\x02\x07x"[..]).await.is_err());
    }

    #[test]
    fn exit_preserves_signed_server_code() {
        assert!(matches!(
            output(&[EXIT, 255, 255, 255, 255]).unwrap(),
            Output::Exit(-1)
        ));
    }

    #[test]
    fn rejects_invalid_exit_payload() {
        assert!(output(&[EXIT, 0]).is_err());
    }
}
