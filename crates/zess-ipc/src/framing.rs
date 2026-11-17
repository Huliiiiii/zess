use std::io::{self, BufRead, Read, Write};

use serde::{Serialize, de::DeserializeOwned};

pub fn encode(message: &impl Serialize) -> serde_json::Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(message)?;
    bytes.push(b'\n');
    Ok(bytes)
}

pub fn write(writer: &mut impl Write, message: &impl Serialize) -> anyhow::Result<()> {
    writer.write_all(&encode(message)?)?;
    Ok(())
}

pub fn read(reader: &mut impl BufRead, maximum: usize) -> io::Result<Option<Vec<u8>>> {
    let mut bytes = Vec::new();
    let count = reader
        .take((maximum + 1) as u64)
        .read_until(b'\n', &mut bytes)?;
    if bytes.len() > maximum {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "message exceeded the size limit",
        ));
    }
    Ok((count > 0).then_some(bytes))
}

pub fn decode<T: DeserializeOwned>(bytes: &[u8]) -> serde_json::Result<T> {
    serde_json::from_slice(bytes)
}

#[derive(Default)]
pub struct Decoder {
    bytes: Vec<u8>,
}

impl Decoder {
    pub fn push(&mut self, bytes: &[u8], maximum: usize) -> anyhow::Result<()> {
        if self.bytes.len().saturating_add(bytes.len()) > maximum {
            anyhow::bail!("input message exceeds limit");
        }
        self.bytes.extend_from_slice(bytes);
        Ok(())
    }

    /// Consumes one fragment split at a newline, buffering only incomplete frames.
    pub fn decode_fragment<T: DeserializeOwned>(
        &mut self,
        fragment: &[u8],
        maximum: usize,
    ) -> anyhow::Result<Option<T>> {
        if self.bytes.is_empty() && fragment.last() == Some(&b'\n') {
            anyhow::ensure!(fragment.len() <= maximum, "input message exceeds limit");
            return Ok(Some(decode(fragment)?));
        }
        self.push(fragment, maximum)?;
        if fragment.last() != Some(&b'\n') {
            return Ok(None);
        }
        let result = decode(&self.bytes);
        self.bytes.clear();
        Ok(Some(result?))
    }

    pub fn decode_next<T: DeserializeOwned>(&mut self) -> serde_json::Result<Option<T>> {
        let Some(end) = self.bytes.iter().position(|byte| *byte == b'\n') else {
            return Ok(None);
        };
        let result = decode(&self.bytes[..=end]);
        self.bytes.drain(..=end);
        result.map(Some)
    }
}
