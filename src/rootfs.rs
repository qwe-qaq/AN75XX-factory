//! Read the firmware file from a user-supplied SquashFS partition backup.
use std::io::{Cursor, Read};
use std::path::Path;

use backhand::compression::{CompressionAction, Compressor, DefaultCompressor};
use backhand::kind::Kind;
use backhand::{BackhandError, FilesystemCompressor, FilesystemReader, InnerNode, SuperBlock};

use crate::fpga::{Firmware, RAW_LIMIT};

const FIRMWARE_PATH: &str = "/lib/firmware/FTTR_TOP.sbit";

struct PureRustV4Compressor;

static PURE_RUST_V4_COMPRESSOR: PureRustV4Compressor = PureRustV4Compressor;

impl CompressionAction for PureRustV4Compressor {
    type Error = BackhandError;
    type Compressor = Compressor;
    type FilesystemCompressor = FilesystemCompressor;
    type SuperBlock = SuperBlock;

    fn decompress(
        &self,
        bytes: &[u8],
        out: &mut Vec<u8>,
        compressor: Self::Compressor,
    ) -> Result<(), Self::Error> {
        if compressor == Compressor::Lzma {
            let mut reader =
                lzma_rust2::LzmaReader::new_mem_limit(Cursor::new(bytes), 64 * 1024, None)?;
            reader.read_to_end(out)?;
            Ok(())
        } else {
            DefaultCompressor.decompress(bytes, out, compressor)
        }
    }

    fn compress(
        &self,
        bytes: &[u8],
        fc: Self::FilesystemCompressor,
        _block_size: u32,
    ) -> Result<Vec<u8>, Self::Error> {
        #[cfg(test)]
        {
            let _ = fc;
            use std::io::Write;
            let mut writer = lzma_rust2::LzmaWriter::new_use_header(
                Vec::new(),
                &lzma_rust2::LzmaOptions::default(),
                Some(bytes.len() as u64),
            )?;
            writer.write_all(bytes)?;
            return Ok(writer.finish()?);
        }
        #[cfg(not(test))]
        {
            let _ = (bytes, fc);
            Err(BackhandError::UnsupportedCompression(
                "read-only SquashFS extractor".into(),
            ))
        }
    }
}

pub fn looks_like_rootfs(data: &[u8]) -> bool {
    data.starts_with(b"hsqs")
}

/// Validate the fields used by the reader before it allocates or shifts by
/// values supplied by the image. A backup may contain padding after bytes_used.
fn validate_header(data: &[u8]) -> Result<(), String> {
    if data.len() < 96 || !looks_like_rootfs(data) {
        return Err("不是有效的 SquashFS 镜像".into());
    }
    let u16_at = |p| u16::from_le_bytes(data[p..p + 2].try_into().unwrap());
    let u32_at = |p| u32::from_le_bytes(data[p..p + 4].try_into().unwrap());
    let u64_at = |p| u64::from_le_bytes(data[p..p + 8].try_into().unwrap());
    let block = u32_at(12);
    let log = u16_at(22);
    let used = u64_at(40);
    if u16_at(28) != 4
        || u16_at(30) != 0
        || !(12..=20).contains(&log)
        || block != 1u32 << log
        || used < 96
        || used > data.len() as u64
        || u32_at(4) == 0
        || u32_at(4) > 2_000_000
        || u32_at(16) > 2_000_000
        || u16_at(26) == 0
    {
        return Err("SquashFS 超级块无效或备份不完整".into());
    }
    for offset in [48, 64, 72] {
        if u64_at(offset) >= used {
            return Err("SquashFS 元数据偏移超出镜像".into());
        }
    }
    for offset in [56, 80, 88] {
        let value = u64_at(offset);
        if value != u64::MAX && value >= used {
            return Err("SquashFS 元数据偏移超出镜像".into());
        }
    }
    Ok(())
}

pub fn extract_firmware(data: &[u8]) -> Result<Firmware, String> {
    validate_header(data)?;
    // The image is an external input. Convert unexpected parser panics into an
    // import error instead of terminating the editor and losing unsaved work.
    std::panic::catch_unwind(|| extract_checked(data))
        .unwrap_or_else(|_| Err("SquashFS 数据损坏，无法解析".into()))
}

fn extract_checked(data: &[u8]) -> Result<Firmware, String> {
    // Limit all reads to the declared filesystem, not any following partition.
    let used = u64::from_le_bytes(data[40..48].try_into().unwrap()) as usize;
    let kind = Kind::new_v4(&PURE_RUST_V4_COMPRESSOR);
    let fs =
        FilesystemReader::from_reader_with_offset_and_kind(Cursor::new(&data[..used]), 0, kind)
            .map_err(|e| format!("打开 SquashFS 失败: {e}"))?;
    let target = Path::new(FIRMWARE_PATH);
    let node = fs
        .files()
        .find(|n| n.fullpath == target)
        .ok_or_else(|| format!("未能读取 {FIRMWARE_PATH}: 未找到文件"))?;
    let file = match &node.inner {
        InnerNode::File(file) => file,
        _ => return Err(format!("{FIRMWARE_PATH} 不是普通文件")),
    };
    let len = file.file_len();
    if len == 0 || len > RAW_LIMIT {
        return Err(format!("固件长度必须为 1..={RAW_LIMIT} 字节，实际 {len}"));
    }
    let mut reader = fs.file(file).reader();
    let mut raw = Vec::with_capacity(len);
    (&mut reader)
        .take(len as u64 + 1)
        .read_to_end(&mut raw)
        .map_err(|e| format!("读取固件失败: {e}"))?;
    if raw.len() != len {
        return Err("固件数据不完整".into());
    }
    Firmware::from_raw(&raw)
}

#[cfg(test)]
pub(crate) fn build_test_squashfs(files: &[(&str, &[u8])]) -> Vec<u8> {
    use backhand::{FilesystemWriter, NodeHeader};

    let mut writer = FilesystemWriter::default();
    writer.set_kind(Kind::new_v4(&PURE_RUST_V4_COMPRESSOR));
    writer.set_compressor(FilesystemCompressor::new(Compressor::Lzma, None).unwrap());
    let dir_header = NodeHeader {
        permissions: 0o755,
        ..NodeHeader::default()
    };
    writer.push_dir_all("lib/firmware", dir_header).unwrap();
    let file_header = NodeHeader {
        permissions: 0o644,
        ..NodeHeader::default()
    };
    for (path, data) in files {
        writer
            .push_file(Cursor::new(*data), path, file_header)
            .unwrap();
    }
    let mut out = Cursor::new(Vec::new());
    writer.write(&mut out).unwrap();
    out.into_inner()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{import, model::Factory};

    const RAW: &[u8] = b"Synthetic SquashFS test firmware; not a device bitstream.";

    fn small_image() -> Vec<u8> {
        build_test_squashfs(&[("lib/firmware/FTTR_TOP.sbit", RAW)])
    }

    fn large_payload() -> Vec<u8> {
        (1..=200_000)
            .map(|n| format!("{n}\n"))
            .collect::<String>()
            .into_bytes()
    }

    fn large_image() -> Vec<u8> {
        let payload = large_payload();
        build_test_squashfs(&[("lib/firmware/FTTR_TOP.sbit", &payload)])
    }

    fn missing_image() -> Vec<u8> {
        build_test_squashfs(&[("lib/firmware/.keep", b"placeholder")])
    }

    #[test]
    fn lzma_rootfs_firmware_survives_compact_export_and_reimport() {
        let image = small_image();
        assert!(looks_like_rootfs(&image));
        let fw = extract_firmware(&image).unwrap();
        assert_eq!(fw.decompress().unwrap(), RAW);
        let mut factory = Factory::new();
        factory.fpga_firmware = Some(fw);
        let packed = factory.encode_1mib();
        let reopened = import::parse_factory_volume(&packed).unwrap();
        assert_eq!(reopened.fpga_firmware.unwrap().decompress().unwrap(), RAW);
    }

    #[test]
    fn extracts_multiple_compressed_blocks_and_fragment() {
        let expected = large_payload();
        let image = large_image();
        let fw = extract_firmware(&image).unwrap();
        assert_eq!(fw.decompress().unwrap(), expected);
    }

    #[test]
    fn missing_file_is_not_imported() {
        assert!(extract_firmware(&missing_image()).is_err());
    }

    #[test]
    fn rejects_destroyed_file_data() {
        let mut broken = large_image();
        let inode_table = u64::from_le_bytes(broken[64..72].try_into().unwrap()) as usize;
        broken[96..inode_table].fill(0);
        assert!(extract_firmware(&broken).is_err());
    }

    #[test]
    fn rejects_bad_or_truncated_superblocks() {
        let image = small_image();
        assert!(extract_firmware(b"hsqs").is_err());
        let mut data = vec![0; 96];
        data[..4].copy_from_slice(b"hsqs");
        data[22..24].copy_from_slice(&u16::MAX.to_le_bytes());
        assert!(extract_firmware(&data).is_err());
        assert!(extract_firmware(&[0; 96]).is_err());
        assert!(extract_firmware(&image[..100]).is_err());
        let mut broken = image;
        broken[40..48].copy_from_slice(&u64::MAX.to_le_bytes());
        assert!(extract_firmware(&broken).is_err());
    }
}
