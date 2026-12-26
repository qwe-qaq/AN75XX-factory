//! Optional gzip-compressed HM2004 FPGA firmware in the compact image.
use std::io::{Read, Write};

use flate2::{bufread::GzDecoder, write::GzEncoder, Compression};

use crate::model::COMPACT_SIZE;

pub const RAW_LIMIT: usize = 8 * 1024 * 1024;
const DATA_MIN: usize = 0x3000;
const MARKER_OFFSET: usize = 0x80;
const MARKER: &[u8; 8] = b"H3CFPGA1";
const FOOTER_SIZE: usize = 32;
const FOOTER_OFFSET: usize = COMPACT_SIZE - FOOTER_SIZE;
const VERSION: u32 = 1;

#[derive(Clone)]
pub struct Firmware {
    compressed: Vec<u8>,
    raw_len: usize,
}

impl Firmware {
    pub fn from_raw(raw: &[u8]) -> Result<Self, String> {
        if raw.is_empty() || raw.len() > RAW_LIMIT {
            return Err(format!("固件长度必须为 1..={RAW_LIMIT} 字节"));
        }
        let mut encoder = GzEncoder::new(Vec::new(), Compression::best());
        encoder.write_all(raw).map_err(|e| e.to_string())?;
        let compressed = encoder.finish().map_err(|e| e.to_string())?;
        if compressed.len() > FOOTER_OFFSET - DATA_MIN {
            return Err(format!(
                "压缩后 {} 字节，超出可用空间 {} 字节",
                compressed.len(),
                FOOTER_OFFSET - DATA_MIN
            ));
        }
        Ok(Self {
            compressed,
            raw_len: raw.len(),
        })
    }

    pub fn raw_len(&self) -> usize {
        self.raw_len
    }
    pub fn compressed_len(&self) -> usize {
        self.compressed.len()
    }

    pub fn decompress(&self) -> Result<Vec<u8>, String> {
        let mut decoder = GzDecoder::new(self.compressed.as_slice());
        let mut raw = Vec::new();
        (&mut decoder)
            .take((self.raw_len + 1) as u64)
            .read_to_end(&mut raw)
            .map_err(|e| format!("固件 gzip 校验失败: {e}"))?;
        if raw.len() != self.raw_len || !decoder.get_ref().is_empty() {
            return Err("固件长度或 gzip 数据不匹配".into());
        }
        Ok(raw)
    }

    pub fn write_to(&self, img: &mut [u8]) {
        let start = FOOTER_OFFSET - self.compressed.len();
        img[MARKER_OFFSET..MARKER_OFFSET + 8].copy_from_slice(MARKER);
        img[start..FOOTER_OFFSET].copy_from_slice(&self.compressed);
        let footer = &mut img[FOOTER_OFFSET..];
        footer.fill(0);
        footer[..8].copy_from_slice(MARKER);
        footer[8..12].copy_from_slice(&VERSION.to_le_bytes());
        footer[12..16].copy_from_slice(&(self.compressed.len() as u32).to_le_bytes());
        footer[16..20].copy_from_slice(&(self.raw_len as u32).to_le_bytes());
    }
}

pub fn read_from(img: &[u8]) -> Result<Option<Firmware>, String> {
    if img.len() != COMPACT_SIZE {
        return Err(format!("1 MiB 镜像长度错误: {}", img.len()));
    }
    let marker = &img[MARKER_OFFSET..MARKER_OFFSET + 8];
    let footer = &img[FOOTER_OFFSET..];
    if marker == &[0xff; 8] && footer.iter().all(|&b| b == 0xff) {
        return Ok(None);
    }
    if marker != MARKER || &footer[..8] != MARKER {
        return Err("下行光固件标记或尾部索引无效".into());
    }
    let word = |off| u32::from_le_bytes(footer[off..off + 4].try_into().unwrap()) as usize;
    let compressed_len = word(12);
    let raw_len = word(16);
    if word(8) != VERSION as usize
        || footer[20..].iter().any(|&b| b != 0)
        || compressed_len == 0
        || compressed_len > FOOTER_OFFSET - DATA_MIN
        || raw_len == 0
        || raw_len > RAW_LIMIT
    {
        return Err("下行光固件索引版本、长度或保留字段无效".into());
    }
    let firmware = Firmware {
        compressed: img[FOOTER_OFFSET - compressed_len..FOOTER_OFFSET].to_vec(),
        raw_len,
    };
    firmware.decompress()?;
    Ok(Some(firmware))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{import, model::Factory};

    fn sample(size: usize) -> Vec<u8> {
        (0..size).map(|i| ((i / 19) % 251) as u8).collect()
    }

    #[test]
    fn firmware_is_end_aligned_and_round_trips_with_factory() {
        let raw = sample(2_087_000);
        let mut factory = Factory::new();
        factory.fpga_firmware = Some(Firmware::from_raw(&raw).unwrap());
        let img = factory.encode_1mib();
        let fw = factory.fpga_firmware.as_ref().unwrap();
        let start = FOOTER_OFFSET - fw.compressed_len();
        assert!(start >= DATA_MIN);
        assert_eq!(&img[start..FOOTER_OFFSET], fw.compressed.as_slice());
        let reopened = import::parse_factory_volume(&img).unwrap();
        assert_eq!(
            reopened
                .fpga_firmware
                .as_ref()
                .unwrap()
                .decompress()
                .unwrap(),
            raw
        );
        assert_eq!(reopened.encode_1mib(), img);
    }

    #[test]
    fn old_image_without_firmware_remains_readable() {
        let img = Factory::new().encode_1mib();
        assert!(import::parse_factory_volume(&img)
            .unwrap()
            .fpga_firmware
            .is_none());
    }

    #[test]
    fn corrupted_index_payload_and_truncated_images_are_rejected() {
        let mut factory = Factory::new();
        factory.fpga_firmware = Some(Firmware::from_raw(&sample(200_000)).unwrap());
        let img = factory.encode_1mib();
        let mut broken = img.clone();
        broken[FOOTER_OFFSET + 12..FOOTER_OFFSET + 16].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(import::parse_factory_volume(&broken).is_err());
        let mut broken = img.clone();
        broken[FOOTER_OFFSET - 1] ^= 1;
        assert!(import::parse_factory_volume(&broken).is_err());
        let mut broken = img.clone();
        broken[MARKER_OFFSET] ^= 1;
        assert!(import::parse_factory_volume(&broken).is_err());
        assert!(import::parse_factory_volume(&img[..COMPACT_SIZE - 1]).is_err());
    }

    #[test]
    fn empty_excessive_and_incompressible_firmware_are_rejected() {
        assert!(Firmware::from_raw(&[]).is_err());
        assert!(Firmware::from_raw(&vec![0; RAW_LIMIT + 1]).is_err());
        let mut state = 0x12345678u32;
        let random: Vec<u8> = (0..COMPACT_SIZE)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            })
            .collect();
        assert!(Firmware::from_raw(&random).is_err());
    }
}
