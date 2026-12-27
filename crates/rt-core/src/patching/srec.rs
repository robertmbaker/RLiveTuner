// Derived from SharpTune (GPL v3 or later). See patching/mod.rs.

//! Motorola S-records, joined into contiguous blocks.

use std::fmt::Write;

use super::Result;

#[derive(Debug, Clone, PartialEq)]
pub struct Blob {
    pub start: u32,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Default)]
pub struct Blobs(pub Vec<Blob>);

impl Blobs {
    pub fn parse(text: &str) -> Result<Self> {
        let mut blobs = Self::default();
        for (n, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let record = parse_record(line).map_err(|e| format!("line {}: {e}", n + 1))?;
            if let Some((start, data)) = record {
                blobs.push(start, data);
            }
        }
        Ok(blobs)
    }

    fn push(&mut self, start: u32, data: Vec<u8>) {
        let next = |b: &Blob| b.start as u64 + b.data.len() as u64;
        match self.0.iter_mut().find(|b| next(b) == start as u64) {
            Some(blob) => blob.data.extend(data),
            None => self.0.push(Blob { start, data }),
        }
    }

    /// Exactly `len` bytes at `start`, if one block holds them all.
    pub fn bytes(&self, start: u32, len: usize) -> Option<&[u8]> {
        self.0.iter().find_map(|b| {
            let from = start.checked_sub(b.start)? as usize;
            b.data.get(from..from.checked_add(len)?)
        })
    }

    /// Everything from `start` to the end of its block.
    pub fn tail(&self, start: u32) -> Option<&[u8]> {
        self.0.iter().find_map(|b| {
            let from = start.checked_sub(b.start)? as usize;
            b.data.get(from..).filter(|d| !d.is_empty())
        })
    }
}

/// The address and content of a data record, or `None` for other records.
fn parse_record(line: &str) -> Result<Option<(u32, Vec<u8>)>> {
    let garbage = || "not an S-record; the file may be damaged".to_string();
    let kind = line
        .strip_prefix('S')
        .and_then(|l| l.bytes().next())
        .ok_or_else(garbage)?;
    let address_len = match kind {
        b'0' | b'1' | b'5' | b'9' => 2,
        b'2' | b'8' => 3,
        b'3' | b'7' => 4,
        _ => return Err(garbage()),
    };
    let bytes = line
        .get(2..)
        .and_then(super::patch::hex_bytes)
        .ok_or_else(garbage)?;
    if bytes.len() < address_len + 2 || bytes[0] as usize != bytes.len() - 1 {
        return Err("the S-record has the wrong length".into());
    }
    if bytes.iter().fold(0u8, |sum, b| sum.wrapping_add(*b)) != 0xFF {
        return Err("the S-record checksum is wrong".into());
    }
    if !matches!(kind, b'1'..=b'3') {
        return Ok(None);
    }
    let (address, data) = bytes[1..bytes.len() - 1].split_at(address_len);
    let address = address.iter().fold(0, |a, b| a << 8 | *b as u32);
    Ok(Some((address, data.to_vec())))
}

/// S3 records of 16 bytes each, with Windows line ends.
pub fn write_records(out: &mut String, start: u32, data: &[u8]) {
    for (n, chunk) in data.chunks(16).enumerate() {
        let address = start.wrapping_add(n as u32 * 16);
        let count = chunk.len() as u8 + 5;
        let mut sum = count;
        let _ = write!(out, "S3{count:02X}{address:08X}");
        for b in address.to_be_bytes() {
            sum = sum.wrapping_add(b);
        }
        for b in chunk {
            sum = sum.wrapping_add(*b);
            let _ = write!(out, "{b:02X}");
        }
        let _ = write!(out, "{:02X}\r\n", !sum);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_round_trip_and_join() {
        let data: Vec<u8> = (0..40).collect();
        let mut text = String::from("S00600004844521B\r\n");
        write_records(&mut text, 0xFF00_2000, &data);
        text.push_str("S70500E000001A\r\n");
        let blobs = Blobs::parse(&text).unwrap();
        let start = 0xFF00_2000;
        assert_eq!(blobs.0, [Blob { start, data }]);
        assert_eq!(blobs.bytes(start + 38, 2), Some(&[38, 39][..]));
        assert_eq!(blobs.bytes(start + 38, 3), None);
        assert_eq!(blobs.bytes(start - 1, 2), None);
    }

    #[test]
    fn damaged_records_are_refused() {
        for bad in ["hello", "S3", "S30DFF00", "S30DFF002000413254423030304EED"] {
            assert!(Blobs::parse(bad).is_err(), "{bad}");
        }
        assert!(Blobs::parse("S30DFF002000413254423030304EEC").is_ok());
    }
}
