//! Android sparse v1 decoder. Expand into a scratch file before a device write.

use super::{DISK_SECTOR, le32, range_end, read_at, reject_encoded_image, reject_nested_rockchip};
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
};

pub(super) const MAGIC: [u8; 4] = [0x3a, 0xff, 0x26, 0xed];

const HEADER_LEN: usize = 28;
const CHUNK_HEADER_LEN: usize = 12;
const RAW: u16 = 0xcac1;
const FILL: u16 = 0xcac2;
const DONT_CARE: u16 = 0xcac3;
const CRC32: u16 = 0xcac4;

struct Header {
    file_header: u64,
    chunk_header: u64,
    block: u64,
    chunks: u64,
    expanded: u64,
    checksum: u32,
}

impl Header {
    fn parse(prefix: &[u8], size: u64) -> Result<Self, String> {
        let header = prefix
            .get(..HEADER_LEN)
            .ok_or("Truncated Android sparse header")?;
        let file_header = u64::from(le16(header, 8));
        let chunk_header = u64::from(le16(header, 10));
        let block = u64::from(le32(header, 12));
        let blocks = u64::from(le32(header, 16));
        let chunks = u64::from(le32(header, 20));
        if !header.starts_with(&MAGIC)
            || le16(header, 4) != 1
            || !(HEADER_LEN as u64..=size).contains(&file_header)
            || chunk_header < CHUNK_HEADER_LEN as u64
            || block == 0
            || block % DISK_SECTOR != 0
            || blocks == 0
            || chunks == 0
            || chunks > (size - file_header) / chunk_header
        {
            return Err("Invalid Android sparse header".into());
        }
        Ok(Self {
            file_header,
            chunk_header,
            block,
            chunks,
            expanded: block
                .checked_mul(blocks)
                .ok_or("Sparse expanded length overflows")?,
            checksum: le32(header, 24),
        })
    }
}

pub(super) fn expanded_size(prefix: &[u8], size: u64) -> Result<u64, String> {
    Ok(Header::parse(prefix, size)?.expanded)
}

/// Expand a complete sparse image within one file region, rejecting any extra
/// bytes. Progress reports logical bytes including zero-filled holes; a zero
/// delta is a cancellation checkpoint. The temporary output is rewound.
pub(crate) fn expand_sparse(
    input: &mut File,
    offset: u64,
    size: u64,
    limit: u64,
    mut progress: impl FnMut(u64) -> Result<(), String>,
) -> Result<(File, u64), String> {
    progress(0)?;
    let end = range_end(
        offset,
        size,
        input.metadata().map_err(io)?.len(),
        "Android sparse image",
    )?;
    let prefix = read_at(input, offset, HEADER_LEN, end)?;
    let header = Header::parse(&prefix, size)?;
    if header.expanded > limit {
        return Err("Sparse expanded image exceeds the target range".into());
    }

    let mut output = tempfile::tempfile().map_err(io)?;
    let mut crc = crc32fast::Hasher::new();
    let mut buffer = vec![0; 128 * 1024];
    let mut file_pos = header.file_header;
    let mut logical = 0_u64;
    for _ in 0..header.chunks {
        let data_pos = range_end(
            file_pos,
            header.chunk_header,
            size,
            "Android sparse chunk header",
        )?;
        // All positions are relative to this sparse image's bounded region.
        input.seek(SeekFrom::Start(offset + file_pos)).map_err(io)?;
        let mut raw = [0; CHUNK_HEADER_LEN];
        input.read_exact(&mut raw).map_err(io)?;
        let kind = le16(&raw, 0);
        let chunk_blocks = u64::from(le32(&raw, 4));
        let total = u64::from(le32(&raw, 8));
        let bytes = chunk_blocks
            .checked_mul(header.block)
            .ok_or("Sparse chunk length overflows")?;
        let payload = match kind {
            RAW if bytes != 0 => bytes,
            FILL if bytes != 0 => 4,
            DONT_CARE if bytes != 0 => 0,
            CRC32 if bytes == 0 => 4,
            _ => return Err("Unsupported or empty Android sparse chunk".into()),
        };
        if header.chunk_header.checked_add(payload) != Some(total) {
            return Err("Invalid Android sparse chunk size".into());
        }
        file_pos = range_end(data_pos, payload, size, "Android sparse chunk data")?;
        logical = logical
            .checked_add(bytes)
            .filter(|&pos| pos <= header.expanded)
            .ok_or("Android sparse chunks exceed declared expanded size")?;
        input.seek(SeekFrom::Start(offset + data_pos)).map_err(io)?;

        if kind == CRC32 {
            progress(0)?;
            let mut expected = [0; 4];
            input.read_exact(&mut expected).map_err(io)?;
            if crc.clone().finalize() != u32::from_le_bytes(expected) {
                return Err("Android sparse CRC32 chunk does not match".into());
            }
            continue;
        }
        if kind == FILL {
            let mut pattern = [0; 4];
            input.read_exact(&mut pattern).map_err(io)?;
            for bytes in buffer.chunks_exact_mut(4) {
                bytes.copy_from_slice(&pattern);
            }
        } else if kind == DONT_CARE {
            buffer.fill(0);
        }
        let mut remaining = bytes;
        while remaining != 0 {
            let count = remaining.min(buffer.len() as u64) as usize;
            let data = &mut buffer[..count];
            if kind == RAW {
                input.read_exact(data).map_err(io)?;
            }
            crc.update(data);
            if kind != DONT_CARE {
                output.write_all(data).map_err(io)?;
            }
            remaining -= count as u64;
            progress(count as u64)?;
        }
        if kind == DONT_CARE {
            output.seek(SeekFrom::Start(logical)).map_err(io)?;
        }
    }
    if logical != header.expanded || file_pos != size {
        return Err("Android sparse image has missing blocks or trailing bytes".into());
    }
    if header.checksum != 0 && crc.finalize() != header.checksum {
        return Err("Android sparse image checksum does not match".into());
    }
    // DONT_CARE ranges stay unwritten in the scratch file and read as zero,
    // including a final hole that was only reached by seeking.
    output.set_len(header.expanded).map_err(io)?;
    let prefix = read_at(&mut output, 0, DISK_SECTOR as usize, header.expanded)?;
    reject_encoded_image(&mut output, &prefix, 0, header.expanded, header.expanded)?;
    reject_nested_rockchip(&prefix, false)?;
    output.rewind().map_err(io)?;
    Ok((output, header.expanded))
}

fn io(error: std::io::Error) -> String {
    format!("Decode Android sparse: {error}")
}

fn le16(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(bytes[offset..offset + 2].try_into().unwrap())
}
