//! Core Storage (FileVault 2 sobre HFS+, macOS 10.7–10.12): solo detección.
//!
//! Se reconoce la cabecera del volumen físico (firma «CS», versión 1, bloque de tipo
//! 0x0010) y se informa de ella. El desbloqueo no está disponible: es un formato
//! legado, poco documentado y sin forma de crear volúmenes reales con los que validarlo.

use blocksmith_io::endian::{le_u16, le_u32, le_u64};
use blocksmith_io::BlockDevice;

use crate::{EncryptionInfo, HeaderCopy, SchemeKind};

const SIGNATURE_OFFSET: usize = 88;

#[derive(Debug, Clone)]
pub struct Header {
    pub block_size: u32,
    pub volume_size: u64,
    pub metadata_blocks: [u64; 4],
}

pub fn probe(dev: &dyn BlockDevice) -> blocksmith_io::IoResult<Option<Header>> {
    if dev.len() < 4096 {
        return Ok(None);
    }
    let b = dev.read_vec(0, 512)?;
    if &b[SIGNATURE_OFFSET..SIGNATURE_OFFSET + 2] != b"CS" || le_u16(&b, 8) != 1 || le_u16(&b, 10) != 0x0010 {
        return Ok(None);
    }
    let block_size = le_u32(&b, 96);
    if !(512..=65536).contains(&block_size) || !block_size.is_power_of_two() {
        return Ok(None);
    }
    Ok(Some(Header {
        block_size,
        volume_size: le_u64(&b, 64),
        metadata_blocks: std::array::from_fn(|i| le_u64(&b, 104 + 8 * i)),
    }))
}

impl Header {
    pub fn info(&self) -> EncryptionInfo {
        EncryptionInfo {
            scheme: SchemeKind::Corestorage,
            cipher: format!("Core Storage, bloques de {} B (FileVault 2 de macOS 10.7–10.12)", self.block_size),
            header_ok: true,
            backup_headers_ok: true,
            protectors: vec![crate::ProtectorKind::Password, crate::ProtectorKind::Recovery],
            uuid: None,
            label: None,
            keyslots: 0,
            data_offset: 0,
            copies: self
                .metadata_blocks
                .iter()
                .enumerate()
                .filter(|(_, b)| **b != 0)
                .map(|(i, b)| HeaderCopy {
                    label: format!("Metadatos, copia {}", i + 1),
                    offset: b * self.block_size as u64,
                    ok: true,
                    detail: Some("no comprobada".into()),
                })
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use blocksmith_io::MemoryDevice;

    #[test]
    fn recognises_the_physical_volume_header() {
        let mut b = vec![0u8; 8192];
        b[8..10].copy_from_slice(&1u16.to_le_bytes());
        b[10..12].copy_from_slice(&0x0010u16.to_le_bytes());
        b[88..90].copy_from_slice(b"CS");
        b[96..100].copy_from_slice(&4096u32.to_le_bytes());
        b[104..112].copy_from_slice(&3u64.to_le_bytes());
        let h = probe(&MemoryDevice::new(b.clone())).unwrap().unwrap();
        assert_eq!(h.info().copies[0].offset, 3 * 4096);
        b[88] = b'X';
        assert!(probe(&MemoryDevice::new(b)).unwrap().is_none());
    }
}
