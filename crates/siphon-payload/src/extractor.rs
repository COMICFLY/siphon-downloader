//! CrAU header parser, partition metadata inspector, and concurrent multi-codec partition extractor
//! with smart HTTP Range coalescing and streaming SHA-256 verification.

use crate::proto::{DeltaArchiveManifest, InstallOperation, OpType, PartitionUpdate};
use crate::source::{
    CRAU_MAGIC, LocatedContainer, PayloadContainerKind, PayloadOrigin, PayloadSource, ZipRomEntry,
    inspect_container, resolve_zip_entry_data_offset,
};
use crate::{PayloadError, Result};
use crc32fast::Hasher as Crc32Hasher;
use flate2::read::DeflateDecoder;
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;
use tokio::sync::{Semaphore, mpsc};
use tokio_util::sync::CancellationToken;

/// Max combined byte span for a single coalesced HTTP Range batch (4 MiB keeps concurrency high & RTT tiny).
const REMOTE_BATCH_MAX_BYTES: u64 = 4 * 1024 * 1024;
/// Max gap between two operations that we still coalesce into one Range fetch (64 KiB).
const REMOTE_BATCH_MAX_GAP: u64 = 64 * 1024;
/// Chunk size for streaming STORE ZIP entry extraction over HTTP Range or local disk.
const ZIP_STREAM_CHUNK_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct PayloadPartitionMeta {
    /// Unique identifier: partition name (`boot`) for CrAU payload, or normalized path (`images/boot.img`) for ROM ZIP entries.
    pub name: String,
    /// Human-facing output/display label (`boot.img` or `images/boot.img`).
    pub display_filename: String,
    pub size_bytes: u64,
    pub download_bytes: u64,
    pub op_count: usize,
    pub codecs: String,
    pub sha256_hex: Option<String>,
    pub crc32_hex: Option<String>,
    pub is_image: bool,
    pub unsupported_ops: usize,
}

#[derive(Debug, Clone)]
pub(crate) enum PayloadInspectMode {
    CrAuManifest(Arc<DeltaArchiveManifest>),
    ZipEntries(Arc<Vec<ZipRomEntry>>),
}

#[derive(Debug, Clone)]
pub struct PayloadInspectInfo {
    pub origin: PayloadOrigin,
    pub source_display: String,
    pub is_remote: bool,
    pub container_kind: PayloadContainerKind,
    pub archive_total_bytes: u64,
    pub payload_offset: u64,
    pub payload_size: u64,
    pub blob_offset: u64,
    pub block_size: u32,
    pub minor_version: u32,
    pub security_patch_level: Option<String>,
    pub partitions: Vec<PayloadPartitionMeta>,
    pub(crate) mode: PayloadInspectMode,
    pub(crate) source: PayloadSource,
}

impl PayloadInspectInfo {
    pub fn is_incremental(&self) -> bool {
        matches!(self.mode, PayloadInspectMode::CrAuManifest(_)) && self.minor_version > 0
    }

    pub fn is_rom_zip_entries(&self) -> bool {
        matches!(self.mode, PayloadInspectMode::ZipEntries(_))
    }
}

#[derive(Debug, Clone)]
pub enum PayloadExtractEvent {
    PartitionStarted {
        name: String,
        total_ops: usize,
        total_download_bytes: u64,
    },
    PartitionProgress {
        name: String,
        done_ops: usize,
        total_ops: usize,
        bytes_fetched: u64,
        total_download_bytes: u64,
        speed_bps: u64,
    },
    PartitionVerifying {
        name: String,
    },
    PartitionFinished {
        name: String,
        output_path: PathBuf,
        verified: Option<bool>,
        elapsed_ms: u64,
    },
    PartitionFailed {
        name: String,
        error: String,
    },
    AllFinished {
        succeeded: usize,
        failed: usize,
        cancelled: bool,
    },
}

/// Inspect a local or remote Android OTA/ROM `.zip` or raw `payload.bin` and parse either
/// its CrAU v2 `payload.bin` partition manifest OR its direct ZIP/ZIP64 ROM image entries
/// using only tiny tail/header reads (never downloading the full multi-GB package!).
pub async fn inspect_payload(origin: PayloadOrigin) -> Result<PayloadInspectInfo> {
    let source = PayloadSource::open(&origin).await?;
    let archive_total_bytes = source.total_size();

    match inspect_container(&source).await? {
        LocatedContainer::Payload(located) => {
            // CrAU v2 header is 24 bytes:
            // [0..4]   magic "CrAU"
            // [4..12]  file_format_version (u64 BE, must be 2)
            // [12..20] manifest_size (u64 BE)
            // [20..24] metadata_signature_size (u32 BE)
            let hdr = source.read_range(located.payload_offset, 24).await?;
            if &hdr[0..4] != CRAU_MAGIC {
                return Err(PayloadError::NotPayload(
                    "payload.bin 头部签名不是 CrAU（可能不是 Android A/B OTA 镜像）".into(),
                ));
            }
            let version = u64::from_be_bytes(hdr[4..12].try_into().unwrap());
            if version != 2 {
                return Err(PayloadError::InvalidManifest(format!(
                    "仅支持 CrAU v2 格式，当前文件版本为 v{version}"
                )));
            }
            let manifest_size = u64::from_be_bytes(hdr[12..20].try_into().unwrap());
            let metadata_sig_size = u32::from_be_bytes(hdr[20..24].try_into().unwrap()) as u64;

            if manifest_size == 0 || manifest_size > 64 * 1024 * 1024 {
                return Err(PayloadError::InvalidManifest(format!(
                    "Manifest 大小异常：{manifest_size} 字节"
                )));
            }

            let manifest_bytes = source
                .read_range(located.payload_offset + 24, manifest_size)
                .await?;
            let manifest = DeltaArchiveManifest::decode(&manifest_bytes)?;
            let blob_offset = located.payload_offset + 24 + manifest_size + metadata_sig_size;

            let mut partitions = Vec::with_capacity(manifest.partitions.len());
            for part in &manifest.partitions {
                let mut download_bytes = 0u64;
                let mut unsupported_ops = 0usize;
                let mut codec_set = BTreeSet::new();
                let mut max_end_block = 0u64;

                for op in &part.operations {
                    codec_set.insert(op.op_type.label());
                    if op.op_type.reads_blob() {
                        download_bytes = download_bytes.saturating_add(op.data_length);
                    }
                    if !op.op_type.is_supported() {
                        unsupported_ops += 1;
                    }
                    for ext in &op.dst_extents {
                        max_end_block =
                            max_end_block.max(ext.start_block.saturating_add(ext.num_blocks));
                    }
                }

                let size_bytes = part
                    .new_partition_info
                    .as_ref()
                    .map(|i| i.size)
                    .filter(|&s| s > 0)
                    .unwrap_or_else(|| {
                        max_end_block.saturating_mul(u64::from(manifest.block_size))
                    });
                let sha256_hex = part
                    .new_partition_info
                    .as_ref()
                    .filter(|i| !i.hash.is_empty())
                    .map(|i| hex::encode(&i.hash));
                let codecs = if codec_set.is_empty() {
                    "EMPTY".to_string()
                } else {
                    codec_set.into_iter().collect::<Vec<_>>().join("+")
                };

                partitions.push(PayloadPartitionMeta {
                    display_filename: format!("{}.img", part.partition_name),
                    name: part.partition_name.clone(),
                    size_bytes,
                    download_bytes,
                    op_count: part.operations.len(),
                    codecs,
                    sha256_hex,
                    crc32_hex: None,
                    is_image: true,
                    unsupported_ops,
                });
            }

            Ok(PayloadInspectInfo {
                source_display: origin.display_label(),
                is_remote: origin.is_remote(),
                origin,
                container_kind: located.container_kind,
                archive_total_bytes,
                payload_offset: located.payload_offset,
                payload_size: located.payload_size,
                blob_offset,
                block_size: manifest.block_size,
                minor_version: manifest.minor_version,
                security_patch_level: manifest.security_patch_level.clone(),
                partitions,
                mode: PayloadInspectMode::CrAuManifest(Arc::new(manifest)),
                source,
            })
        }
        LocatedContainer::RomZipFiles(mut entries) => {
            // Sort ROM image files first (root-relevant first), then other archive files
            entries.sort_by(|a, b| {
                let a_img = is_rom_image_filename(&a.filename);
                let b_img = is_rom_image_filename(&b.filename);
                let a_root = is_common_root_partition(&a.path);
                let b_root = is_common_root_partition(&b.path);
                b_img
                    .cmp(&a_img)
                    .then_with(|| b_root.cmp(&a_root))
                    .then_with(|| a.path.to_ascii_lowercase().cmp(&b.path.to_ascii_lowercase()))
            });

            let partitions = entries
                .iter()
                .map(|e| {
                    let (codecs, unsupported_ops) = match e.compression_method {
                        0 => ("STORE".to_string(), 0),
                        8 => ("DEFLATE".to_string(), 0),
                        m => (format!("ZIP-{m}"), 1),
                    };
                    PayloadPartitionMeta {
                        name: e.path.clone(),
                        display_filename: e.path.clone(),
                        size_bytes: e.uncompressed_size,
                        download_bytes: e.compressed_size,
                        op_count: 1,
                        codecs,
                        sha256_hex: None,
                        crc32_hex: Some(format!("{:08x}", e.crc32)),
                        is_image: is_rom_image_filename(&e.filename),
                        unsupported_ops,
                    }
                })
                .collect();

            Ok(PayloadInspectInfo {
                source_display: origin.display_label(),
                is_remote: origin.is_remote(),
                origin,
                container_kind: PayloadContainerKind::RomZipEntries,
                archive_total_bytes,
                payload_offset: 0,
                payload_size: archive_total_bytes,
                blob_offset: 0,
                block_size: 4096,
                minor_version: 0,
                security_patch_level: None,
                partitions,
                mode: PayloadInspectMode::ZipEntries(Arc::new(entries)),
                source,
            })
        }
    }
}

/// Returns true if a ZIP entry filename is a firmware / partition image commonly found in ROM packages.
pub fn is_rom_image_filename(name: &str) -> bool {
    let base = name.rsplit('/').next().unwrap_or(name).to_ascii_lowercase();
    base.ends_with(".img")
        || base.ends_with(".bin")
        || base.ends_with(".mbn")
        || base.ends_with(".elf")
        || base.ends_with(".fw")
        || base.ends_with(".raw")
        || base.ends_with(".sparse")
        || base.ends_with(".dat")
        || base.ends_with(".dat.br")
        || base.ends_with(".iso")
}

/// Returns true if a URL or filename looks like a ROM / OTA `.zip` or `payload.bin` package
/// that supports selective image extraction.
pub fn is_rom_candidate_url_or_name(raw: &str) -> bool {
    let clean = raw
        .trim()
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    clean.ends_with(".zip") || clean.ends_with("/payload.bin") || clean == "payload.bin"
}

/// Common Android Root / Flash partition names for 1-click preset selection.
/// Works on both CrAU partition names (`boot`) and nested ROM ZIP paths (`images/boot.img`).
pub fn is_common_root_partition(name: &str) -> bool {
    let base = name
        .replace('\\', "/")
        .rsplit('/')
        .next()
        .unwrap_or(name)
        .to_ascii_lowercase();
    let stem = base.strip_suffix(".img").unwrap_or(&base);
    matches!(
        stem,
        "boot"
            | "init_boot"
            | "vendor_boot"
            | "vendor_kernel_boot"
            | "recovery"
            | "dtbo"
            | "vbmeta"
            | "vbmeta_system"
            | "vbmeta_vendor"
    ) || stem.starts_with("bootloader-")
        || stem.starts_with("radio-")
}

/// Extract selected partitions / ROM ZIP entries to `output_dir`,
/// streaming real-time progress events and verifying SHA-256 (CrAU) or CRC-32 (ZIP) when enabled.
pub async fn extract_partitions(
    info: Arc<PayloadInspectInfo>,
    selected_names: Vec<String>,
    output_dir: PathBuf,
    concurrency: usize,
    verify_checksum: bool,
    cancel: CancellationToken,
    events_tx: mpsc::UnboundedSender<PayloadExtractEvent>,
) {
    if let Err(e) = tokio::fs::create_dir_all(&output_dir).await {
        for name in &selected_names {
            let _ = events_tx.send(PayloadExtractEvent::PartitionFailed {
                name: name.clone(),
                error: format!("创建输出目录失败：{e}"),
            });
        }
        let _ = events_tx.send(PayloadExtractEvent::AllFinished {
            succeeded: 0,
            failed: selected_names.len(),
            cancelled: false,
        });
        return;
    }

    let workers = concurrency.clamp(1, 16);
    let mut succeeded = 0usize;
    let mut failed = 0usize;

    match &info.mode {
        PayloadInspectMode::CrAuManifest(manifest) => {
            for name in selected_names {
                if cancel.is_cancelled() {
                    break;
                }
                let Some(part) = manifest
                    .partitions
                    .iter()
                    .find(|p| p.partition_name == name)
                else {
                    failed += 1;
                    let _ = events_tx.send(PayloadExtractEvent::PartitionFailed {
                        name,
                        error: "Manifest 中未找到该分区".into(),
                    });
                    continue;
                };

                let start = Instant::now();
                match extract_single_partition(
                    &info,
                    part,
                    &output_dir,
                    workers,
                    verify_checksum,
                    &cancel,
                    &events_tx,
                )
                .await
                {
                    Ok((output_path, verified)) => {
                        succeeded += 1;
                        let _ = events_tx.send(PayloadExtractEvent::PartitionFinished {
                            name,
                            output_path,
                            verified,
                            elapsed_ms: start.elapsed().as_millis() as u64,
                        });
                    }
                    Err(PayloadError::Cancelled) => {
                        break;
                    }
                    Err(e) => {
                        failed += 1;
                        let _ = events_tx.send(PayloadExtractEvent::PartitionFailed {
                            name,
                            error: e.to_string(),
                        });
                    }
                }
            }
        }
        PayloadInspectMode::ZipEntries(entries) => {
            let mut basename_counts: HashMap<String, usize> = HashMap::new();
            for sel in &selected_names {
                if let Some(e) = entries.iter().find(|x| &x.path == sel) {
                    *basename_counts
                        .entry(e.filename.to_ascii_lowercase())
                        .or_insert(0) += 1;
                }
            }

            for name in selected_names {
                if cancel.is_cancelled() {
                    break;
                }
                let Some(entry) = entries.iter().find(|e| e.path == name) else {
                    failed += 1;
                    let _ = events_tx.send(PayloadExtractEvent::PartitionFailed {
                        name,
                        error: "ZIP 中央目录中未找到该文件".into(),
                    });
                    continue;
                };

                let disambiguate = basename_counts
                    .get(&entry.filename.to_ascii_lowercase())
                    .copied()
                    .unwrap_or(0)
                    > 1;
                let start = Instant::now();
                match extract_single_zip_entry(
                    &info.source,
                    entry,
                    &output_dir,
                    disambiguate,
                    workers,
                    verify_checksum,
                    &cancel,
                    &events_tx,
                )
                .await
                {
                    Ok((output_path, verified)) => {
                        succeeded += 1;
                        let _ = events_tx.send(PayloadExtractEvent::PartitionFinished {
                            name,
                            output_path,
                            verified,
                            elapsed_ms: start.elapsed().as_millis() as u64,
                        });
                    }
                    Err(PayloadError::Cancelled) => {
                        break;
                    }
                    Err(e) => {
                        failed += 1;
                        let _ = events_tx.send(PayloadExtractEvent::PartitionFailed {
                            name,
                            error: e.to_string(),
                        });
                    }
                }
            }
        }
    }

    let _ = events_tx.send(PayloadExtractEvent::AllFinished {
        succeeded,
        failed,
        cancelled: cancel.is_cancelled(),
    });
}

fn sanitize_path_component(raw: &str) -> String {
    raw.chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            _ => c,
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
async fn extract_single_zip_entry(
    source: &PayloadSource,
    entry: &ZipRomEntry,
    output_dir: &Path,
    disambiguate_name: bool,
    workers: usize,
    verify_crc32: bool,
    cancel: &CancellationToken,
    events_tx: &mpsc::UnboundedSender<PayloadExtractEvent>,
) -> Result<(PathBuf, Option<bool>)> {
    if !matches!(entry.compression_method, 0 | 8) {
        return Err(PayloadError::UnsupportedOperation(format!(
            "条目 {} 使用了暂不支持的 ZIP 压缩方式 method={}（目前支持 STORE / DEFLATE）",
            entry.path, entry.compression_method
        )));
    }

    let data_offset = resolve_zip_entry_data_offset(source, entry.local_header_offset).await?;
    let total_download_bytes = entry.compressed_size;
    let total_chunks = if total_download_bytes == 0 {
        1
    } else {
        total_download_bytes.div_ceil(ZIP_STREAM_CHUNK_BYTES) as usize
    };

    let _ = events_tx.send(PayloadExtractEvent::PartitionStarted {
        name: entry.path.clone(),
        total_ops: total_chunks,
        total_download_bytes,
    });

    let out_filename = if disambiguate_name {
        sanitize_path_component(&entry.path)
    } else {
        sanitize_path_component(&entry.filename)
    };
    let out_path = output_dir.join(out_filename);

    let started_at = Instant::now();
    let last_emit_ms = Arc::new(AtomicU64::new(0));

    if entry.compression_method == 0 {
        // STORE: parallel chunked Range fetch + positional write
        let out_path_create = out_path.clone();
        let target_size = entry.uncompressed_size;
        let out_file = tokio::task::spawn_blocking(move || -> Result<Arc<std::fs::File>> {
            let f = std::fs::OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .read(true)
                .open(&out_path_create)?;
            f.set_len(target_size)?;
            Ok(Arc::new(f))
        })
        .await
        .map_err(|e| PayloadError::Io(std::io::Error::other(e.to_string())))??;

        let sem = Arc::new(Semaphore::new(workers));
        let mut join_set = tokio::task::JoinSet::new();
        let done_chunks = Arc::new(AtomicUsize::new(0));
        let bytes_fetched = Arc::new(AtomicU64::new(0));

        let mut offset_in_entry = 0u64;
        while offset_in_entry < entry.compressed_size {
            if cancel.is_cancelled() {
                join_set.abort_all();
                while join_set.join_next().await.is_some() {}
                drop(out_file);
                let _ = std::fs::remove_file(&out_path);
                return Err(PayloadError::Cancelled);
            }
            let chunk_len = (entry.compressed_size - offset_in_entry).min(ZIP_STREAM_CHUNK_BYTES);
            let permit = tokio::select! {
                _ = cancel.cancelled() => {
                    join_set.abort_all();
                    while join_set.join_next().await.is_some() {}
                    drop(out_file);
                    let _ = std::fs::remove_file(&out_path);
                    return Err(PayloadError::Cancelled);
                }
                p = sem.clone().acquire_owned() => p.map_err(|_| PayloadError::Cancelled)?,
            };

            let src = source.clone();
            let out_f = Arc::clone(&out_file);
            let cancel_c = cancel.clone();
            let done_c = Arc::clone(&done_chunks);
            let fetched_c = Arc::clone(&bytes_fetched);
            let last_ms_c = Arc::clone(&last_emit_ms);
            let tx_c = events_tx.clone();
            let entry_name = entry.path.clone();
            let abs_src_off = data_offset + offset_in_entry;
            let dst_off = offset_in_entry;

            join_set.spawn(async move {
                let _permit = permit;
                let data = tokio::select! {
                    _ = cancel_c.cancelled() => return Err(PayloadError::Cancelled),
                    res = src.read_range(abs_src_off, chunk_len) => res?,
                };
                let fetched_now = fetched_c
                    .fetch_add(chunk_len, Ordering::Relaxed)
                    .saturating_add(chunk_len);

                tokio::task::spawn_blocking(move || write_file_exact_at(&out_f, dst_off, &data))
                    .await
                    .map_err(|e| PayloadError::Io(std::io::Error::other(e.to_string())))??;

                let done_now = done_c.fetch_add(1, Ordering::Relaxed) + 1;
                let elapsed_ms = started_at.elapsed().as_millis() as u64;
                let prev_ms = last_ms_c.load(Ordering::Relaxed);
                if done_now >= total_chunks
                    || (elapsed_ms.saturating_sub(prev_ms) >= 100
                        && last_ms_c
                            .compare_exchange(
                                prev_ms,
                                elapsed_ms,
                                Ordering::Relaxed,
                                Ordering::Relaxed,
                            )
                            .is_ok())
                {
                    let elapsed_secs = (elapsed_ms as f64 / 1000.0).max(0.05);
                    let speed_bps = (fetched_now as f64 / elapsed_secs) as u64;
                    let _ = tx_c.send(PayloadExtractEvent::PartitionProgress {
                        name: entry_name,
                        done_ops: done_now.min(total_chunks),
                        total_ops: total_chunks,
                        bytes_fetched: fetched_now.min(total_download_bytes),
                        total_download_bytes,
                        speed_bps,
                    });
                }
                Ok(())
            });

            offset_in_entry += chunk_len;
        }

        while let Some(res) = join_set.join_next().await {
            match res {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    join_set.abort_all();
                    while join_set.join_next().await.is_some() {}
                    drop(out_file);
                    let _ = std::fs::remove_file(&out_path);
                    return Err(e);
                }
                Err(join_err) => {
                    join_set.abort_all();
                    while join_set.join_next().await.is_some() {}
                    drop(out_file);
                    let _ = std::fs::remove_file(&out_path);
                    return Err(PayloadError::Io(std::io::Error::other(join_err.to_string())));
                }
            }
        }
        drop(out_file);

        if cancel.is_cancelled() {
            let _ = std::fs::remove_file(&out_path);
            return Err(PayloadError::Cancelled);
        }

        let verified = if verify_crc32 && entry.crc32 != 0 {
            let _ = events_tx.send(PayloadExtractEvent::PartitionVerifying {
                name: entry.path.clone(),
            });
            let p_verify = out_path.clone();
            let actual_crc = tokio::task::spawn_blocking(move || -> Result<u32> {
                let mut f = std::fs::File::open(&p_verify)?;
                let mut hasher = Crc32Hasher::new();
                let mut buf = vec![0u8; 256 * 1024];
                loop {
                    let n = f.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    hasher.update(&buf[..n]);
                }
                Ok(hasher.finalize())
            })
            .await
            .map_err(|e| PayloadError::Io(std::io::Error::other(e.to_string())))??;

            if actual_crc != entry.crc32 {
                return Err(PayloadError::HashMismatch(format!(
                    "条目 {} CRC-32 校验不匹配（期望 {:08x}，实际 {:08x}）",
                    entry.path, entry.crc32, actual_crc
                )));
            }
            Some(true)
        } else {
            None
        };

        return Ok((out_path, verified));
    }

    // DEFLATE (method 8): fetch compressed bytes in 4 MiB Range chunks, then stream-inflate & compute CRC-32
    let mut compressed = Vec::with_capacity(entry.compressed_size.min(64 * 1024 * 1024) as usize);
    let mut offset_in_entry = 0u64;
    let mut chunk_idx = 0usize;
    while offset_in_entry < entry.compressed_size {
        if cancel.is_cancelled() {
            return Err(PayloadError::Cancelled);
        }
        let chunk_len = (entry.compressed_size - offset_in_entry).min(ZIP_STREAM_CHUNK_BYTES);
        let part = tokio::select! {
            _ = cancel.cancelled() => return Err(PayloadError::Cancelled),
            res = source.read_range(data_offset + offset_in_entry, chunk_len) => res?,
        };
        compressed.extend_from_slice(&part);
        offset_in_entry += chunk_len;
        chunk_idx += 1;

        let elapsed_ms = started_at.elapsed().as_millis() as u64;
        let prev_ms = last_emit_ms.load(Ordering::Relaxed);
        if chunk_idx >= total_chunks || elapsed_ms.saturating_sub(prev_ms) >= 100 {
            last_emit_ms.store(elapsed_ms, Ordering::Relaxed);
            let elapsed_secs = (elapsed_ms as f64 / 1000.0).max(0.05);
            let speed_bps = (offset_in_entry as f64 / elapsed_secs) as u64;
            let _ = events_tx.send(PayloadExtractEvent::PartitionProgress {
                name: entry.path.clone(),
                done_ops: chunk_idx.min(total_chunks),
                total_ops: total_chunks,
                bytes_fetched: offset_in_entry.min(total_download_bytes),
                total_download_bytes,
                speed_bps,
            });
        }
    }

    if verify_crc32 {
        let _ = events_tx.send(PayloadExtractEvent::PartitionVerifying {
            name: entry.path.clone(),
        });
    }

    let out_path_inflate = out_path.clone();
    let expected_crc = entry.crc32;
    let entry_path_err = entry.path.clone();
    let cancel_inflate = cancel.clone();
    let actual_crc = tokio::task::spawn_blocking(move || -> Result<u32> {
        let mut decoder = DeflateDecoder::new(compressed.as_slice());
        let mut out_f = std::fs::File::create(&out_path_inflate)?;
        let mut hasher = Crc32Hasher::new();
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            if cancel_inflate.is_cancelled() {
                drop(out_f);
                let _ = std::fs::remove_file(&out_path_inflate);
                return Err(PayloadError::Cancelled);
            }
            let n = decoder
                .read(&mut buf)
                .map_err(|e| PayloadError::Decompress(format!("DEFLATE 解压失败：{e}")))?;
            if n == 0 {
                break;
            }
            out_f.write_all(&buf[..n])?;
            if verify_crc32 {
                hasher.update(&buf[..n]);
            }
        }
        Ok(hasher.finalize())
    })
    .await
    .map_err(|e| PayloadError::Io(std::io::Error::other(e.to_string())))??;

    let verified = if verify_crc32 && expected_crc != 0 {
        if actual_crc != expected_crc {
            let _ = std::fs::remove_file(&out_path);
            return Err(PayloadError::HashMismatch(format!(
                "条目 {} CRC-32 校验不匹配（期望 {:08x}，实际 {:08x}）",
                entry_path_err, expected_crc, actual_crc
            )));
        }
        Some(true)
    } else {
        None
    };

    Ok((out_path, verified))
}

#[derive(Debug)]
struct OpBatch {
    /// Absolute offset in source (including `blob_offset`) of the first byte in this batch.
    src_start: u64,
    /// Total length to fetch in one Range read.
    src_len: u64,
    /// Indices into `part.operations` covered by this batch.
    op_indices: Vec<usize>,
}

fn build_op_batches(
    ops: &[InstallOperation],
    blob_offset: u64,
    is_remote: bool,
) -> (Vec<usize>, Vec<OpBatch>) {
    let mut zero_ops = Vec::new();
    let mut blob_indices = Vec::new();
    for (idx, op) in ops.iter().enumerate() {
        if op.op_type.reads_blob() && op.data_length > 0 {
            blob_indices.push(idx);
        } else {
            zero_ops.push(idx);
        }
    }

    // Sort by source offset so adjacent operations coalesce into crisp Range requests!
    blob_indices.sort_by_key(|&i| ops[i].data_offset);

    let max_span = if is_remote {
        REMOTE_BATCH_MAX_BYTES
    } else {
        // 4 MiB batches keep multi-core decompression saturated with minimal task-scheduling overhead.
        4 * 1024 * 1024
    };
    let max_gap = if is_remote { REMOTE_BATCH_MAX_GAP } else { 0 };

    let mut batches: Vec<OpBatch> = Vec::new();
    for idx in blob_indices {
        let op = &ops[idx];
        let op_start = blob_offset.saturating_add(op.data_offset);
        let op_end = op_start.saturating_add(op.data_length);

        if let Some(last) = batches.last_mut() {
            let last_end = last.src_start + last.src_len;
            let gap = op_start.saturating_sub(last_end);
            let merged_end = last_end.max(op_end);
            let merged_len = merged_end - last.src_start;
            if op_start >= last.src_start && gap <= max_gap && merged_len <= max_span {
                last.src_len = merged_len;
                last.op_indices.push(idx);
                continue;
            }
        }
        batches.push(OpBatch {
            src_start: op_start,
            src_len: op.data_length,
            op_indices: vec![idx],
        });
    }

    (zero_ops, batches)
}

async fn extract_single_partition(
    info: &PayloadInspectInfo,
    part: &PartitionUpdate,
    output_dir: &Path,
    workers: usize,
    verify_sha256: bool,
    cancel: &CancellationToken,
    events_tx: &mpsc::UnboundedSender<PayloadExtractEvent>,
) -> Result<(PathBuf, Option<bool>)> {
    if let Some(bad) = part.operations.iter().find(|o| !o.op_type.is_supported()) {
        return Err(PayloadError::UnsupportedOperation(format!(
            "分区 {} 包含增量差分操作 {:?}，仅支持完整 OTA（Full OTA）解包",
            part.partition_name, bad.op_type
        )));
    }

    let block_size = u64::from(info.block_size);
    let mut computed_size = 0u64;
    let mut total_download_bytes = 0u64;
    for op in &part.operations {
        if op.op_type.reads_blob() {
            total_download_bytes = total_download_bytes.saturating_add(op.data_length);
        }
        for ext in &op.dst_extents {
            computed_size = computed_size.max(
                ext.start_block
                    .saturating_add(ext.num_blocks)
                    .saturating_mul(block_size),
            );
        }
    }
    let target_size = part
        .new_partition_info
        .as_ref()
        .map(|i| i.size)
        .filter(|&s| s > 0)
        .unwrap_or(computed_size);

    let total_ops = part.operations.len();
    let _ = events_tx.send(PayloadExtractEvent::PartitionStarted {
        name: part.partition_name.clone(),
        total_ops,
        total_download_bytes,
    });

    let safe_name: String = part
        .partition_name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            _ => c,
        })
        .collect();
    let out_path = output_dir.join(format!("{safe_name}.img"));

    // Pre-create zero-filled output image of exact `target_size` (so ZERO/DISCARD ops are already zeroed!)
    let out_path_create = out_path.clone();
    let out_file = tokio::task::spawn_blocking(move || -> Result<Arc<std::fs::File>> {
        let f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .read(true)
            .open(&out_path_create)?;
        f.set_len(target_size)?;
        Ok(Arc::new(f))
    })
    .await
    .map_err(|e| PayloadError::Io(std::io::Error::other(e.to_string())))??;

    let (zero_ops, batches) =
        build_op_batches(&part.operations, info.blob_offset, info.is_remote);

    let done_ops = Arc::new(AtomicUsize::new(zero_ops.len()));
    let bytes_fetched = Arc::new(AtomicU64::new(0));
    // Throttle UI progress emissions to ~10 Hz (100 ms) so multi-GB local extraction never floods the GUI thread.
    let last_emit_ms = Arc::new(AtomicU64::new(0));
    let started_at = Instant::now();
    let sem = Arc::new(Semaphore::new(workers));
    let mut join_set = tokio::task::JoinSet::new();

    if !zero_ops.is_empty() {
        let _ = events_tx.send(PayloadExtractEvent::PartitionProgress {
            name: part.partition_name.clone(),
            done_ops: zero_ops.len(),
            total_ops,
            bytes_fetched: 0,
            total_download_bytes,
            speed_bps: 0,
        });
    }

    let blob_offset = info.blob_offset;
    for batch in batches {
        if cancel.is_cancelled() {
            join_set.abort_all();
            while join_set.join_next().await.is_some() {}
            drop(out_file);
            let _ = std::fs::remove_file(&out_path);
            return Err(PayloadError::Cancelled);
        }

        let permit = tokio::select! {
            _ = cancel.cancelled() => {
                join_set.abort_all();
                while join_set.join_next().await.is_some() {}
                drop(out_file);
                let _ = std::fs::remove_file(&out_path);
                return Err(PayloadError::Cancelled);
            }
            p = sem.clone().acquire_owned() => p.map_err(|_| PayloadError::Cancelled)?,
        };

        let ops_owned: Vec<InstallOperation> = batch
            .op_indices
            .iter()
            .map(|&i| part.operations[i].clone())
            .collect();
        let src = info.source.clone();
        let out_f = Arc::clone(&out_file);
        let cancel_c = cancel.clone();
        let done_ops_c = Arc::clone(&done_ops);
        let bytes_fetched_c = Arc::clone(&bytes_fetched);
        let last_emit_ms_c = Arc::clone(&last_emit_ms);
        let tx_c = events_tx.clone();
        let part_name = part.partition_name.clone();

        join_set.spawn(async move {
            let _permit = permit;
            if cancel_c.is_cancelled() {
                return Err(PayloadError::Cancelled);
            }

            let raw_batch = tokio::select! {
                _ = cancel_c.cancelled() => return Err(PayloadError::Cancelled),
                res = src.read_range(batch.src_start, batch.src_len) => res?,
            };
            let fetched_now = bytes_fetched_c
                .fetch_add(batch.src_len, Ordering::Relaxed)
                .saturating_add(batch.src_len);

            let batch_start = batch.src_start;
            let op_count = ops_owned.len();

            tokio::task::spawn_blocking(move || -> Result<()> {
                for op in &ops_owned {
                    let abs_op = blob_offset.saturating_add(op.data_offset);
                    let rel = (abs_op - batch_start) as usize;
                    let len = op.data_length as usize;
                    if rel.saturating_add(len) > raw_batch.len() {
                        return Err(PayloadError::InvalidManifest(
                            "操作数据切片超出批量拉取范围".into(),
                        ));
                    }
                    let slice = &raw_batch[rel..rel + len];
                    if let Some(expected_op_hash) = &op.data_sha256_hash {
                        let actual = Sha256::digest(slice);
                        if actual.as_slice() != expected_op_hash.as_slice() {
                            return Err(PayloadError::HashMismatch(format!(
                                "分区操作块 SHA-256 校验失败（偏移 {}）",
                                op.data_offset
                            )));
                        }
                    }

                    let decoded = decompress_op(op.op_type, slice)?;
                    write_decoded_to_extents(&out_f, &decoded, &op.dst_extents, block_size, target_size)?;
                }
                Ok(())
            })
            .await
            .map_err(|e| PayloadError::Io(std::io::Error::other(e.to_string())))??;

            let done_now = done_ops_c
                .fetch_add(op_count, Ordering::Relaxed)
                .saturating_add(op_count);
            let elapsed_ms = started_at.elapsed().as_millis() as u64;
            let prev_ms = last_emit_ms_c.load(Ordering::Relaxed);
            let is_final_op = done_now >= total_ops;
            if is_final_op
                || (elapsed_ms.saturating_sub(prev_ms) >= 100
                    && last_emit_ms_c
                        .compare_exchange(
                            prev_ms,
                            elapsed_ms,
                            Ordering::Relaxed,
                            Ordering::Relaxed,
                        )
                        .is_ok())
            {
                let elapsed_secs = (elapsed_ms as f64 / 1000.0).max(0.05);
                let speed_bps = (fetched_now as f64 / elapsed_secs) as u64;
                let _ = tx_c.send(PayloadExtractEvent::PartitionProgress {
                    name: part_name,
                    done_ops: done_now.min(total_ops),
                    total_ops,
                    bytes_fetched: fetched_now.min(total_download_bytes),
                    total_download_bytes,
                    speed_bps,
                });
            }
            Ok(())
        });
    }

    while let Some(res) = join_set.join_next().await {
        match res {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                join_set.abort_all();
                while join_set.join_next().await.is_some() {}
                drop(out_file);
                let _ = std::fs::remove_file(&out_path);
                return Err(e);
            }
            Err(join_err) => {
                join_set.abort_all();
                while join_set.join_next().await.is_some() {}
                drop(out_file);
                let _ = std::fs::remove_file(&out_path);
                return Err(PayloadError::Io(std::io::Error::other(join_err.to_string())));
            }
        }
    }

    drop(out_file);

    if cancel.is_cancelled() {
        let _ = std::fs::remove_file(&out_path);
        return Err(PayloadError::Cancelled);
    }

    let verified = if verify_sha256
        && let Some(expected_hash) = part
            .new_partition_info
            .as_ref()
            .map(|i| i.hash.clone())
            .filter(|h| !h.is_empty())
    {
        let _ = events_tx.send(PayloadExtractEvent::PartitionVerifying {
            name: part.partition_name.clone(),
        });
        let p_verify = out_path.clone();
        let actual = tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
            let mut f = std::fs::File::open(&p_verify)?;
            let mut hasher = Sha256::new();
            let mut buf = vec![0u8; 256 * 1024];
            loop {
                let n = f.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
            }
            Ok(hasher.finalize().to_vec())
        })
        .await
        .map_err(|e| PayloadError::Io(std::io::Error::other(e.to_string())))??;

        let ok = actual == expected_hash;
        if !ok {
            return Err(PayloadError::HashMismatch(format!(
                "分区 {} 镜像 SHA-256 校验不匹配（期望 {}，实际 {}）",
                part.partition_name,
                hex::encode(&expected_hash[..8.min(expected_hash.len())]),
                hex::encode(&actual[..8.min(actual.len())]),
            )));
        }
        Some(true)
    } else {
        None
    };

    Ok((out_path, verified))
}

fn decompress_op(op_type: OpType, compressed: &[u8]) -> Result<Vec<u8>> {
    match op_type {
        OpType::Replace => Ok(compressed.to_vec()),
        OpType::ReplaceBz => {
            let mut dec = bzip2_rs::DecoderReader::new(compressed);
            let mut out = Vec::new();
            dec.read_to_end(&mut out)
                .map_err(|e| PayloadError::Decompress(format!("bzip2 解压失败：{e}")))?;
            Ok(out)
        }
        OpType::ReplaceXz => {
            let mut dec = lzma_rust2::XzReader::new(compressed, true);
            let mut out = Vec::new();
            dec.read_to_end(&mut out)
                .map_err(|e| PayloadError::Decompress(format!("XZ 解压失败：{e}")))?;
            Ok(out)
        }
        OpType::Zstd => {
            let mut dec = ruzstd::decoding::StreamingDecoder::new(compressed)
                .map_err(|e| PayloadError::Decompress(format!("ZSTD 解码器初始化失败：{e}")))?;
            let mut out = Vec::new();
            dec.read_to_end(&mut out)
                .map_err(|e| PayloadError::Decompress(format!("ZSTD 解压失败：{e}")))?;
            Ok(out)
        }
        OpType::Zero | OpType::Discard => Ok(Vec::new()),
        OpType::Unsupported(v) => Err(PayloadError::UnsupportedOperation(format!(
            "不支持的操作类型 type={v}"
        ))),
    }
}

fn write_decoded_to_extents(
    file: &std::fs::File,
    decoded: &[u8],
    extents: &[crate::proto::Extent],
    block_size: u64,
    target_size: u64,
) -> Result<()> {
    let mut cursor = 0usize;
    for ext in extents {
        if cursor >= decoded.len() {
            break;
        }
        let dst_offset = ext.start_block.saturating_mul(block_size);
        if dst_offset >= target_size {
            continue;
        }
        let max_for_ext = ext.num_blocks.saturating_mul(block_size);
        let max_for_file = target_size - dst_offset;
        let to_write = max_for_ext
            .min(max_for_file)
            .min((decoded.len() - cursor) as u64) as usize;
        if to_write == 0 {
            continue;
        }
        write_file_exact_at(file, dst_offset, &decoded[cursor..cursor + to_write])?;
        cursor += to_write;
    }
    Ok(())
}

#[cfg(windows)]
fn write_file_exact_at(file: &std::fs::File, mut offset: u64, mut data: &[u8]) -> Result<()> {
    use std::os::windows::fs::FileExt;
    while !data.is_empty() {
        let n = file.seek_write(data, offset)?;
        if n == 0 {
            return Err(PayloadError::Io(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "写入分区镜像返回 0 字节",
            )));
        }
        offset += n as u64;
        data = &data[n..];
    }
    Ok(())
}

#[cfg(not(windows))]
fn write_file_exact_at(file: &std::fs::File, offset: u64, data: &[u8]) -> Result<()> {
    use std::io::{Seek, SeekFrom, Write};
    let mut cloned = file.try_clone()?;
    cloned.seek(SeekFrom::Start(offset))?;
    cloned.write_all(data)?;
    Ok(())
}
