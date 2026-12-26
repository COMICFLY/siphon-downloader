//! Zero-codegen Protobuf wire-format decoder for AOSP `update_metadata.proto` (`DeltaArchiveManifest`).

use crate::{PayloadError, Result};

/// AOSP `InstallOperation::Type` enum values from `system/update_engine/update_metadata.proto`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OpType {
    /// Uncompressed raw replacement data (`0`).
    Replace,
    /// Bzip2-compressed replacement data (`1`).
    ReplaceBz,
    /// Zero-filled blocks (`6`).
    Zero,
    /// Discarded/unallocated blocks — treated as zeros (`7`).
    Discard,
    /// XZ/LZMA2-compressed replacement data (`8`).
    ReplaceXz,
    /// Zstandard-compressed replacement data (`14`, Android 14+).
    Zstd,
    /// Delta / differential or unknown operation type (e.g. SOURCE_COPY, BROTLI_BSDIFF, PUFFDIFF).
    Unsupported(u32),
}

impl OpType {
    pub fn from_proto(val: u32) -> Self {
        match val {
            0 => Self::Replace,
            1 => Self::ReplaceBz,
            6 => Self::Zero,
            7 => Self::Discard,
            8 => Self::ReplaceXz,
            14 => Self::Zstd,
            other => Self::Unsupported(other),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Replace => "RAW",
            Self::ReplaceBz => "BZ2",
            Self::Zero => "ZERO",
            Self::Discard => "DISCARD",
            Self::ReplaceXz => "XZ",
            Self::Zstd => "ZSTD",
            Self::Unsupported(_) => "DELTA",
        }
    }

    pub fn is_supported(self) -> bool {
        !matches!(self, Self::Unsupported(_))
    }

    pub fn reads_blob(self) -> bool {
        matches!(
            self,
            Self::Replace | Self::ReplaceBz | Self::ReplaceXz | Self::Zstd
        )
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Extent {
    pub start_block: u64,
    pub num_blocks: u64,
}

#[derive(Debug, Clone)]
pub struct InstallOperation {
    pub op_type: OpType,
    pub data_offset: u64,
    pub data_length: u64,
    pub dst_extents: Vec<Extent>,
    pub data_sha256_hash: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Default)]
pub struct PartitionInfo {
    pub size: u64,
    pub hash: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct PartitionUpdate {
    pub partition_name: String,
    pub new_partition_info: Option<PartitionInfo>,
    pub operations: Vec<InstallOperation>,
}

#[derive(Debug, Clone)]
pub struct DeltaArchiveManifest {
    pub block_size: u32,
    pub minor_version: u32,
    pub partitions: Vec<PartitionUpdate>,
    pub security_patch_level: Option<String>,
}

impl DeltaArchiveManifest {
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let mut cur = WireCursor::new(bytes);
        let mut block_size: u32 = 4096;
        let mut minor_version: u32 = 0;
        let mut partitions: Vec<PartitionUpdate> = Vec::new();
        let mut security_patch_level: Option<String> = None;

        while !cur.is_eof() {
            let (field_num, wire_type) = cur.read_tag()?;
            match (field_num, wire_type) {
                (3, 0) => {
                    let v = cur.read_varint()? as u32;
                    if v > 0 {
                        block_size = v;
                    }
                }
                (12, 0) => {
                    minor_version = cur.read_varint()? as u32;
                }
                (13, 2) => {
                    let sub = cur.read_bytes()?;
                    partitions.push(decode_partition_update(sub)?);
                }
                (18, 2) => {
                    let s = std::str::from_utf8(cur.read_bytes()?)
                        .map_err(|_| PayloadError::InvalidManifest("安全补丁级别 UTF-8 无效".into()))?;
                    let trimmed = s.trim();
                    if !trimmed.is_empty() {
                        security_patch_level = Some(trimmed.to_string());
                    }
                }
                _ => cur.skip_field(wire_type)?,
            }
        }

        if partitions.is_empty() {
            return Err(PayloadError::InvalidManifest(
                "DeltaArchiveManifest 中未包含任何分区定义".into(),
            ));
        }

        Ok(Self {
            block_size,
            minor_version,
            partitions,
            security_patch_level,
        })
    }
}

fn decode_partition_update(bytes: &[u8]) -> Result<PartitionUpdate> {
    let mut cur = WireCursor::new(bytes);
    let mut partition_name = String::new();
    let mut new_partition_info = None;
    let mut operations = Vec::new();

    while !cur.is_eof() {
        let (field_num, wire_type) = cur.read_tag()?;
        match (field_num, wire_type) {
            (1, 2) => {
                let s = std::str::from_utf8(cur.read_bytes()?)
                    .map_err(|_| PayloadError::InvalidManifest("分区名 UTF-8 无效".into()))?;
                partition_name = s.to_string();
            }
            (7, 2) => {
                new_partition_info = Some(decode_partition_info(cur.read_bytes()?)?);
            }
            (8, 2) => {
                operations.push(decode_install_operation(cur.read_bytes()?)?);
            }
            _ => cur.skip_field(wire_type)?,
        }
    }

    Ok(PartitionUpdate {
        partition_name,
        new_partition_info,
        operations,
    })
}

fn decode_partition_info(bytes: &[u8]) -> Result<PartitionInfo> {
    let mut cur = WireCursor::new(bytes);
    let mut info = PartitionInfo::default();
    while !cur.is_eof() {
        let (field_num, wire_type) = cur.read_tag()?;
        match (field_num, wire_type) {
            (1, 0) => info.size = cur.read_varint()?,
            (2, 2) => info.hash = cur.read_bytes()?.to_vec(),
            _ => cur.skip_field(wire_type)?,
        }
    }
    Ok(info)
}

fn decode_install_operation(bytes: &[u8]) -> Result<InstallOperation> {
    let mut cur = WireCursor::new(bytes);
    let mut op_type = OpType::Replace;
    let mut data_offset = 0u64;
    let mut data_length = 0u64;
    let mut dst_extents = Vec::new();
    let mut data_sha256_hash = None;

    while !cur.is_eof() {
        let (field_num, wire_type) = cur.read_tag()?;
        match (field_num, wire_type) {
            (1, 0) => op_type = OpType::from_proto(cur.read_varint()? as u32),
            (2, 0) => data_offset = cur.read_varint()?,
            (3, 0) => data_length = cur.read_varint()?,
            (6, 2) => dst_extents.push(decode_extent(cur.read_bytes()?)?),
            (7, 2) => {
                let h = cur.read_bytes()?;
                if !h.is_empty() {
                    data_sha256_hash = Some(h.to_vec());
                }
            }
            _ => cur.skip_field(wire_type)?,
        }
    }

    Ok(InstallOperation {
        op_type,
        data_offset,
        data_length,
        dst_extents,
        data_sha256_hash,
    })
}

fn decode_extent(bytes: &[u8]) -> Result<Extent> {
    let mut cur = WireCursor::new(bytes);
    let mut ext = Extent::default();
    while !cur.is_eof() {
        let (field_num, wire_type) = cur.read_tag()?;
        match (field_num, wire_type) {
            (1, 0) => ext.start_block = cur.read_varint()?,
            (2, 0) => ext.num_blocks = cur.read_varint()?,
            _ => cur.skip_field(wire_type)?,
        }
    }
    Ok(ext)
}

struct WireCursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> WireCursor<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.buf.len()
    }

    fn read_varint(&mut self) -> Result<u64> {
        let mut out = 0u64;
        let mut shift = 0u32;
        for _ in 0..10 {
            if self.pos >= self.buf.len() {
                return Err(PayloadError::InvalidManifest("Protobuf varint 截断".into()));
            }
            let b = self.buf[self.pos];
            self.pos += 1;
            out |= u64::from(b & 0x7F) << shift;
            if (b & 0x80) == 0 {
                return Ok(out);
            }
            shift += 7;
        }
        Err(PayloadError::InvalidManifest("Protobuf varint 溢出".into()))
    }

    fn read_tag(&mut self) -> Result<(u32, u8)> {
        let raw = self.read_varint()?;
        let wire_type = (raw & 0x07) as u8;
        let field_num = (raw >> 3) as u32;
        if field_num == 0 {
            return Err(PayloadError::InvalidManifest("Protobuf field_number=0 无效".into()));
        }
        Ok((field_num, wire_type))
    }

    fn read_bytes(&mut self) -> Result<&'a [u8]> {
        let len = self.read_varint()? as usize;
        if self.pos.saturating_add(len) > self.buf.len() {
            return Err(PayloadError::InvalidManifest(
                "Protobuf length-delimited 字段越界".into(),
            ));
        }
        let slice = &self.buf[self.pos..self.pos + len];
        self.pos += len;
        Ok(slice)
    }

    fn skip_field(&mut self, wire_type: u8) -> Result<()> {
        match wire_type {
            0 => {
                let _ = self.read_varint()?;
                Ok(())
            }
            1 => {
                if self.pos + 8 > self.buf.len() {
                    return Err(PayloadError::InvalidManifest("Protobuf fixed64 截断".into()));
                }
                self.pos += 8;
                Ok(())
            }
            2 => {
                let _ = self.read_bytes()?;
                Ok(())
            }
            5 => {
                if self.pos + 4 > self.buf.len() {
                    return Err(PayloadError::InvalidManifest("Protobuf fixed32 截断".into()));
                }
                self.pos += 4;
                Ok(())
            }
            other => Err(PayloadError::InvalidManifest(format!(
                "不支持的 Protobuf wire_type={other}"
            ))),
        }
    }
}

#[cfg(test)]
pub(crate) mod test_encode {
    use super::*;

    fn push_varint(out: &mut Vec<u8>, mut v: u64) {
        loop {
            let mut b = (v & 0x7F) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            out.push(b);
            if v == 0 {
                break;
            }
        }
    }

    fn push_tag(out: &mut Vec<u8>, field: u32, wire: u8) {
        push_varint(out, ((field as u64) << 3) | (wire as u64));
    }

    fn push_bytes(out: &mut Vec<u8>, field: u32, data: &[u8]) {
        push_tag(out, field, 2);
        push_varint(out, data.len() as u64);
        out.extend_from_slice(data);
    }

    pub fn encode_manifest(manifest: &DeltaArchiveManifest) -> Vec<u8> {
        let mut out = Vec::new();
        push_tag(&mut out, 3, 0);
        push_varint(&mut out, manifest.block_size as u64);
        push_tag(&mut out, 12, 0);
        push_varint(&mut out, manifest.minor_version as u64);
        for p in &manifest.partitions {
            let mut pb = Vec::new();
            push_bytes(&mut pb, 1, p.partition_name.as_bytes());
            if let Some(info) = &p.new_partition_info {
                let mut ib = Vec::new();
                push_tag(&mut ib, 1, 0);
                push_varint(&mut ib, info.size);
                if !info.hash.is_empty() {
                    push_bytes(&mut ib, 2, &info.hash);
                }
                push_bytes(&mut pb, 7, &ib);
            }
            for op in &p.operations {
                let mut ob = Vec::new();
                let ty = match op.op_type {
                    OpType::Replace => 0,
                    OpType::ReplaceBz => 1,
                    OpType::Zero => 6,
                    OpType::Discard => 7,
                    OpType::ReplaceXz => 8,
                    OpType::Zstd => 14,
                    OpType::Unsupported(v) => v,
                };
                push_tag(&mut ob, 1, 0);
                push_varint(&mut ob, ty as u64);
                push_tag(&mut ob, 2, 0);
                push_varint(&mut ob, op.data_offset);
                push_tag(&mut ob, 3, 0);
                push_varint(&mut ob, op.data_length);
                for ext in &op.dst_extents {
                    let mut eb = Vec::new();
                    push_tag(&mut eb, 1, 0);
                    push_varint(&mut eb, ext.start_block);
                    push_tag(&mut eb, 2, 0);
                    push_varint(&mut eb, ext.num_blocks);
                    push_bytes(&mut ob, 6, &eb);
                }
                if let Some(h) = &op.data_sha256_hash {
                    push_bytes(&mut ob, 7, h);
                }
                push_bytes(&mut pb, 8, &ob);
            }
            push_bytes(&mut out, 13, &pb);
        }
        if let Some(spl) = &manifest.security_patch_level {
            push_bytes(&mut out, 18, spl.as_bytes());
        }
        out
    }
}
