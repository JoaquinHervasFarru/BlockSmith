//! Sector de arranque de NTFS (BPB ampliado) y su copia al final del volumen.

use blocksmith_io::endian::{le_u16, le_u64};

#[derive(Debug, Clone)]
pub struct BootSector {
    pub bytes_per_sector: u32,
    pub cluster_size: u32,
    /// Sectores del volumen sin contar la copia del sector de arranque (que va detrás).
    pub total_sectors: u64,
    pub mft_lcn: u64,
    pub mftmirr_lcn: u64,
    pub record_size: u32,
    pub index_block_size: u32,
    pub serial: u64,
    pub raw: Vec<u8>,
}

/// Tamaño codificado en un byte con signo: positivo, en clústeres; negativo, 2^-v bytes.
fn clusters_or_shift(v: u8, cluster: u32) -> Option<u32> {
    let v = v as i8;
    if v > 0 {
        cluster.checked_mul(v as u32)
    } else if (-31..=-9).contains(&v) {
        Some(1u32 << (-(v as i32)))
    } else {
        None
    }
}

impl BootSector {
    pub fn parse(b: &[u8]) -> Option<Self> {
        if b.len() < 512 || &b[3..11] != b"NTFS    " || le_u16(b, 0x1FE) != 0xAA55 {
            return None;
        }
        let bps = le_u16(b, 0x0B) as u32;
        if !matches!(bps, 256 | 512 | 1024 | 2048 | 4096) {
            return None;
        }
        let spc = b[0x0D];
        // Clústeres grandes: el byte guarda -log2(sectores por clúster).
        let spc = if spc <= 0x80 { spc as u32 } else { 1u32.checked_shl(256 - spc as u32)? };
        if spc == 0 || !spc.is_power_of_two() {
            return None;
        }
        let cluster = bps.checked_mul(spc)?;
        let record_size = clusters_or_shift(b[0x40], cluster)?;
        let index_block_size = clusters_or_shift(b[0x44], cluster)?;
        if !record_size.is_power_of_two() || record_size < 512 || !index_block_size.is_power_of_two() {
            return None;
        }
        Some(Self {
            bytes_per_sector: bps,
            cluster_size: cluster,
            total_sectors: le_u64(b, 0x28),
            mft_lcn: le_u64(b, 0x30),
            mftmirr_lcn: le_u64(b, 0x38),
            record_size,
            index_block_size,
            serial: le_u64(b, 0x48),
            raw: b[..512].to_vec(),
        })
    }

    pub fn total_clusters(&self) -> u64 {
        self.total_sectors * self.bytes_per_sector as u64 / self.cluster_size as u64
    }

    /// Offset de la copia del sector de arranque: el sector que sigue al último del volumen.
    pub fn backup_offset(&self) -> u64 {
        self.total_sectors * self.bytes_per_sector as u64
    }
}
