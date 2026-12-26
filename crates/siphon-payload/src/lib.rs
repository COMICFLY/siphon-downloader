//! Pure-Rust Android OTA `payload.bin` inspector & extractor (Payload Dumper engine).
//! Supports local `.zip` / `payload.bin` files as well as remote HTTP/HTTPS Range extraction
//! directly from multi-GB Android OTA `.zip` URLs without downloading the entire archive.

pub mod extractor;
pub mod proto;
pub mod source;

pub use extractor::{
    PayloadExtractEvent, PayloadInspectInfo, PayloadPartitionMeta, extract_partitions,
    inspect_payload, is_common_root_partition, is_rom_candidate_url_or_name,
    is_rom_image_filename,
};
pub use proto::{DeltaArchiveManifest, Extent, InstallOperation, OpType, PartitionUpdate};
pub use source::{PayloadContainerKind, PayloadOrigin};

use thiserror::Error;

#[derive(Debug, Error)]
pub enum PayloadError {
    #[error("{0}")]
    InvalidSource(String),
    #[error("{0}")]
    NotPayload(String),
    #[error("ZIP 结构解析失败：{0}")]
    InvalidZip(String),
    #[error("Payload Manifest 解析失败：{0}")]
    InvalidManifest(String),
    #[error("网络读取失败：{0}")]
    Http(String),
    #[error("读取偏移越界（offset={offset}, len={len}, total={total}）")]
    OutOfBounds { offset: u64, len: u64, total: u64 },
    #[error("{0}")]
    Decompress(String),
    #[error("{0}")]
    UnsupportedOperation(String),
    #[error("{0}")]
    HashMismatch(String),
    #[error("操作已取消")]
    Cancelled,
    #[error("I/O 错误：{0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, PayloadError>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::PartitionInfo;
    use crate::proto::test_encode::encode_manifest;
    use axum::Router;
    use axum::body::Body;
    use axum::extract::State;
    use axum::http::{HeaderMap, StatusCode, header};
    use axum::response::Response;
    use axum::routing::get;
    use sha2::{Digest, Sha256};
    use std::io::Write;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    fn build_synthetic_payload_bin() -> (Vec<u8>, Vec<u8>, Vec<u8>) {
        let block_size = 4096u32;

        // Partition 1: `init_boot` (16 KiB, REPLACE raw + ZERO)
        let mut init_boot_img = vec![0u8; 4 * 4096];
        for (i, b) in init_boot_img[..2 * 4096].iter_mut().enumerate() {
            *b = ((i * 29 + 7) % 251) as u8;
        }
        // blocks 2..4 remain zero (ZERO op)
        let init_boot_hash = Sha256::digest(&init_boot_img).to_vec();

        // Partition 2: `boot` (24 KiB, REPLACE_XZ compressed!)
        let mut boot_img = vec![0u8; 6 * 4096];
        for (i, b) in boot_img.iter_mut().enumerate() {
            *b = ((i * 13 + i / 64) % 241) as u8;
        }
        let boot_hash = Sha256::digest(&boot_img).to_vec();
        let mut boot_xz = Vec::new();
        {
            let mut enc = lzma_rust2::XzWriter::new(
                &mut boot_xz,
                lzma_rust2::XzOptions::with_preset(1),
            )
            .unwrap();
            enc.write_all(&boot_img).unwrap();
            enc.finish().unwrap();
        }

        let mut blob = Vec::new();
        let init_op_offset = blob.len() as u64;
        let init_raw_data = &init_boot_img[..2 * 4096];
        blob.extend_from_slice(init_raw_data);
        let init_op_hash = Sha256::digest(init_raw_data).to_vec();

        let boot_op_offset = blob.len() as u64;
        blob.extend_from_slice(&boot_xz);
        let boot_op_hash = Sha256::digest(&boot_xz).to_vec();

        let manifest = DeltaArchiveManifest {
            block_size,
            minor_version: 0,
            security_patch_level: Some("2026-11-05".to_string()),
            partitions: vec![
                PartitionUpdate {
                    partition_name: "init_boot".into(),
                    new_partition_info: Some(PartitionInfo {
                        size: init_boot_img.len() as u64,
                        hash: init_boot_hash,
                    }),
                    operations: vec![
                        InstallOperation {
                            op_type: OpType::Replace,
                            data_offset: init_op_offset,
                            data_length: init_raw_data.len() as u64,
                            dst_extents: vec![Extent {
                                start_block: 0,
                                num_blocks: 2,
                            }],
                            data_sha256_hash: Some(init_op_hash),
                        },
                        InstallOperation {
                            op_type: OpType::Zero,
                            data_offset: 0,
                            data_length: 0,
                            dst_extents: vec![Extent {
                                start_block: 2,
                                num_blocks: 2,
                            }],
                            data_sha256_hash: None,
                        },
                    ],
                },
                PartitionUpdate {
                    partition_name: "boot".into(),
                    new_partition_info: Some(PartitionInfo {
                        size: boot_img.len() as u64,
                        hash: boot_hash,
                    }),
                    operations: vec![InstallOperation {
                        op_type: OpType::ReplaceXz,
                        data_offset: boot_op_offset,
                        data_length: boot_xz.len() as u64,
                        dst_extents: vec![Extent {
                            start_block: 0,
                            num_blocks: 6,
                        }],
                        data_sha256_hash: Some(boot_op_hash),
                    }],
                },
            ],
        };

        let manifest_bytes = encode_manifest(&manifest);
        let mut payload = Vec::new();
        payload.extend_from_slice(b"CrAU");
        payload.extend_from_slice(&2u64.to_be_bytes());
        payload.extend_from_slice(&(manifest_bytes.len() as u64).to_be_bytes());
        payload.extend_from_slice(&0u32.to_be_bytes()); // metadata_signature_size = 0
        payload.extend_from_slice(&manifest_bytes);
        payload.extend_from_slice(&blob);

        (payload, init_boot_img, boot_img)
    }

    /// Package `payload.bin` plus a dummy 512 KiB filler entry into a stored ZIP archive
    /// (with optional ZIP64 EOCD & extra field to test ZIP64 parsing too!).
    fn build_stored_ota_zip(payload_bytes: &[u8], use_zip64: bool) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd = Vec::new();
        let filler = vec![0xABu8; 256 * 1024];

        let entries: &[(&str, &[u8])] = &[
            ("META-INF/com/android/metadata", b"ota-type=AB\n"),
            ("dummy_large_padding.bin", &filler),
            ("payload.bin", payload_bytes),
        ];

        for (name, data) in entries {
            let name_bytes = name.as_bytes();
            let local_off = out.len() as u64;
            let sz = data.len() as u64;

            // Local file header
            out.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
            out.extend_from_slice(&45u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // method = STORE
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes()); // crc unused for seeking
            out.extend_from_slice(&(sz as u32).to_le_bytes());
            out.extend_from_slice(&(sz as u32).to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(data);

            // Central directory entry
            let mut extra = Vec::new();
            let (cd_sz32, cd_off32) = if use_zip64 {
                extra.extend_from_slice(&0x0001u16.to_le_bytes());
                extra.extend_from_slice(&24u16.to_le_bytes());
                extra.extend_from_slice(&sz.to_le_bytes());
                extra.extend_from_slice(&sz.to_le_bytes());
                extra.extend_from_slice(&local_off.to_le_bytes());
                (0xFFFF_FFFFu32, 0xFFFF_FFFFu32)
            } else {
                (sz as u32, local_off as u32)
            };

            cd.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
            cd.extend_from_slice(&45u16.to_le_bytes());
            cd.extend_from_slice(&45u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes()); // STORE
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&cd_sz32.to_le_bytes());
            cd.extend_from_slice(&cd_sz32.to_le_bytes());
            cd.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            cd.extend_from_slice(&(extra.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&cd_off32.to_le_bytes());
            cd.extend_from_slice(name_bytes);
            cd.extend_from_slice(&extra);
        }

        let cd_offset = out.len() as u64;
        let cd_size = cd.len() as u64;
        out.extend_from_slice(&cd);

        if use_zip64 {
            let z64_eocd_off = out.len() as u64;
            // ZIP64 EOCD (56 bytes)
            out.extend_from_slice(&0x0606_4B50u32.to_le_bytes());
            out.extend_from_slice(&44u64.to_le_bytes());
            out.extend_from_slice(&45u16.to_le_bytes());
            out.extend_from_slice(&45u16.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&(entries.len() as u64).to_le_bytes());
            out.extend_from_slice(&(entries.len() as u64).to_le_bytes());
            out.extend_from_slice(&cd_size.to_le_bytes());
            out.extend_from_slice(&cd_offset.to_le_bytes());

            // ZIP64 EOCD Locator (20 bytes)
            out.extend_from_slice(&0x0706_4B50u32.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&z64_eocd_off.to_le_bytes());
            out.extend_from_slice(&1u32.to_le_bytes());

            // Standard EOCD with 0xFFFFFFFF sentinels
            out.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0xFFFFu16.to_le_bytes());
            out.extend_from_slice(&0xFFFFu16.to_le_bytes());
            out.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
            out.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
        } else {
            out.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
            out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
            out.extend_from_slice(&(cd_size as u32).to_le_bytes());
            out.extend_from_slice(&(cd_offset as u32).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
        }

        out
    }

    #[tokio::test]
    async fn local_zip64_and_raw_payload_extract_and_verify_sha256() {
        let (payload, expected_init_boot, expected_boot) = build_synthetic_payload_bin();
        let zip64 = build_stored_ota_zip(&payload, true);

        let tmp = tempfile::tempdir().unwrap();
        let zip_path = tmp.path().join("ota_zip64.zip");
        std::fs::write(&zip_path, &zip64).unwrap();

        let info = Arc::new(
            inspect_payload(PayloadOrigin::LocalFile(zip_path))
                .await
                .unwrap(),
        );
        assert_eq!(info.container_kind, PayloadContainerKind::ZipArchive);
        assert_eq!(info.security_patch_level.as_deref(), Some("2026-11-05"));
        assert_eq!(info.partitions.len(), 2);

        let out_dir = tmp.path().join("extracted");
        let (tx, mut rx) = mpsc::unbounded_channel();
        extract_partitions(
            Arc::clone(&info),
            vec!["init_boot".into(), "boot".into()],
            out_dir.clone(),
            4,
            true,
            CancellationToken::new(),
            tx,
        )
        .await;

        let mut verified_cnt = 0;
        while let Ok(ev) = rx.try_recv() {
            if let PayloadExtractEvent::PartitionFinished { verified: Some(true), .. } = ev {
                verified_cnt += 1;
            }
            if let PayloadExtractEvent::PartitionFailed { name, error } = ev {
                panic!("partition {name} failed: {error}");
            }
        }
        assert_eq!(verified_cnt, 2);
        assert_eq!(std::fs::read(out_dir.join("init_boot.img")).unwrap(), expected_init_boot);
        assert_eq!(std::fs::read(out_dir.join("boot.img")).unwrap(), expected_boot);
    }

    #[derive(Clone)]
    struct RangeState {
        data: Arc<Vec<u8>>,
        bytes_served: Arc<AtomicU64>,
    }

    async fn serve_range(State(st): State<RangeState>, headers: HeaderMap) -> Response<Body> {
        let total = st.data.len();
        if let Some(range_val) = headers.get(header::RANGE).and_then(|v| v.to_str().ok())
            && let Some(spec) = range_val.strip_prefix("bytes=")
            && let Some((s, e)) = spec.split_once('-')
        {
            let start: usize = s.parse().unwrap_or(0);
            let end: usize = e.parse::<usize>().unwrap_or(total - 1).min(total - 1);
            let slice = st.data[start..=end].to_vec();
            st.bytes_served
                .fetch_add(slice.len() as u64, Ordering::Relaxed);
            return Response::builder()
                .status(StatusCode::PARTIAL_CONTENT)
                .header(header::ACCEPT_RANGES, "bytes")
                .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{total}"))
                .header(header::CONTENT_LENGTH, slice.len())
                .body(Body::from(slice))
                .unwrap();
        }
        Response::builder()
            .status(StatusCode::OK)
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::CONTENT_LENGTH, total)
            .body(Body::from(st.data.as_ref().clone()))
            .unwrap()
    }

    #[tokio::test]
    async fn remote_http_range_extracts_only_selected_partition_without_full_download() {
        let (payload, _expected_init_boot, expected_boot) = build_synthetic_payload_bin();
        let zip_bytes = build_stored_ota_zip(&payload, true);
        let zip_len = zip_bytes.len() as u64;
        let bytes_served = Arc::new(AtomicU64::new(0));

        let app = Router::new()
            .route("/ota.zip", get(serve_range))
            .with_state(RangeState {
                data: Arc::new(zip_bytes),
                bytes_served: Arc::clone(&bytes_served),
            });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let origin = PayloadOrigin::RemoteUrl {
            url: format!("http://{addr}/ota.zip"),
            proxy_url: None,
            user_agent: "SiphonTest/0.9".into(),
            headers: std::collections::BTreeMap::new(),
        };
        let info = Arc::new(inspect_payload(origin).await.unwrap());
        assert!(info.is_remote);
        assert_eq!(info.container_kind, PayloadContainerKind::ZipArchive);
        assert_eq!(info.partitions.len(), 2);

        let tmp = tempfile::tempdir().unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        extract_partitions(
            Arc::clone(&info),
            vec!["boot".into()],
            tmp.path().to_path_buf(),
            4,
            true,
            CancellationToken::new(),
            tx,
        )
        .await;

        let mut finished_ok = false;
        while let Ok(ev) = rx.try_recv() {
            if let PayloadExtractEvent::PartitionFinished {
                name,
                verified: Some(true),
                ..
            } = ev
                && name == "boot"
            {
                finished_ok = true;
            }
        }
        assert!(finished_ok);
        assert_eq!(std::fs::read(tmp.path().join("boot.img")).unwrap(), expected_boot);

        // Verify we transferred far less than the full OTA zip (never touched the 256 KiB filler!)
        let served = bytes_served.load(Ordering::Relaxed);
        assert!(
            served < zip_len / 2,
            "expected selective range download < half of {zip_len}, served {served}"
        );
    }

    /// Build a Fastboot/Factory-style ROM ZIP (no payload.bin) with mixed STORE and DEFLATE entries + real CRC-32.
    fn build_rom_entries_zip(entries: &[(&str, &[u8], u16)]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cd = Vec::new();

        for &(name, raw_data, method) in entries {
            let mut crc_h = crc32fast::Hasher::new();
            crc_h.update(raw_data);
            let crc = crc_h.finalize();

            let payload: Vec<u8> = if method == 8 {
                let mut enc =
                    flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
                enc.write_all(raw_data).unwrap();
                enc.finish().unwrap()
            } else {
                raw_data.to_vec()
            };

            let name_bytes = name.as_bytes();
            let local_off = out.len() as u64;
            let comp_sz = payload.len() as u32;
            let uncomp_sz = raw_data.len() as u32;

            // Local file header
            out.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
            out.extend_from_slice(&20u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&method.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&comp_sz.to_le_bytes());
            out.extend_from_slice(&uncomp_sz.to_le_bytes());
            out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes());
            out.extend_from_slice(name_bytes);
            out.extend_from_slice(&payload);

            // Central directory entry
            cd.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&20u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&method.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&crc.to_le_bytes());
            cd.extend_from_slice(&comp_sz.to_le_bytes());
            cd.extend_from_slice(&uncomp_sz.to_le_bytes());
            cd.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u16.to_le_bytes());
            cd.extend_from_slice(&0u32.to_le_bytes());
            cd.extend_from_slice(&(local_off as u32).to_le_bytes());
            cd.extend_from_slice(name_bytes);
        }

        let cd_offset = out.len() as u32;
        let cd_size = cd.len() as u32;
        out.extend_from_slice(&cd);

        out.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        out.extend_from_slice(&cd_size.to_le_bytes());
        out.extend_from_slice(&cd_offset.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out
    }

    #[tokio::test]
    async fn remote_rom_zip_selectively_extracts_deflate_and_stored_images_with_crc32() {
        let boot_raw: Vec<u8> = (0..24 * 1024).map(|i| ((i * 17 + 3) % 251) as u8).collect();
        let vbmeta_raw: Vec<u8> = (0..8 * 1024).map(|i| ((i * 31 + 11) % 239) as u8).collect();
        let super_huge = vec![0xCDu8; 512 * 1024];
        let script_raw = b"fastboot flash boot images/boot.img\n";

        let rom_zip = build_rom_entries_zip(&[
            ("flash_all.bat", script_raw, 0),
            ("images/super.img", &super_huge, 0),
            ("images/boot.img", &boot_raw, 8),
            ("images/vbmeta.img", &vbmeta_raw, 0),
        ]);
        let zip_len = rom_zip.len() as u64;
        let bytes_served = Arc::new(AtomicU64::new(0));

        let app = Router::new()
            .route("/fastboot_rom.zip", get(serve_range))
            .with_state(RangeState {
                data: Arc::new(rom_zip),
                bytes_served: Arc::clone(&bytes_served),
            });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let origin = PayloadOrigin::RemoteUrl {
            url: format!("http://{addr}/fastboot_rom.zip"),
            proxy_url: None,
            user_agent: "SiphonTest/0.9".into(),
            headers: std::collections::BTreeMap::new(),
        };
        let info = Arc::new(inspect_payload(origin).await.unwrap());
        assert_eq!(info.container_kind, PayloadContainerKind::RomZipEntries);
        assert!(info.is_rom_zip_entries());
        assert_eq!(info.partitions.len(), 4);
        assert!(
            info.partitions
                .iter()
                .find(|p| p.name == "images/boot.img")
                .unwrap()
                .is_image
        );
        assert!(
            !info
                .partitions
                .iter()
                .find(|p| p.name == "flash_all.bat")
                .unwrap()
                .is_image
        );

        let tmp = tempfile::tempdir().unwrap();
        let (tx, mut rx) = mpsc::unbounded_channel();
        extract_partitions(
            Arc::clone(&info),
            vec!["images/boot.img".into(), "images/vbmeta.img".into()],
            tmp.path().to_path_buf(),
            4,
            true,
            CancellationToken::new(),
            tx,
        )
        .await;

        let mut verified_cnt = 0usize;
        while let Ok(ev) = rx.try_recv() {
            if let PayloadExtractEvent::PartitionFinished {
                verified: Some(true),
                ..
            } = ev
            {
                verified_cnt += 1;
            }
            if let PayloadExtractEvent::PartitionFailed { name, error } = ev {
                panic!("entry {name} failed: {error}");
            }
        }
        assert_eq!(verified_cnt, 2);
        assert_eq!(std::fs::read(tmp.path().join("boot.img")).unwrap(), boot_raw);
        assert_eq!(
            std::fs::read(tmp.path().join("vbmeta.img")).unwrap(),
            vbmeta_raw
        );

        let served = bytes_served.load(Ordering::Relaxed);
        assert!(
            served < zip_len / 4,
            "expected selective ROM image download < 1/4 of {zip_len}, served {served}"
        );
    }
}
