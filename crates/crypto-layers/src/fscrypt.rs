//! fscrypt (cifrado por carpetas de ext4): solo detección. Los metadatos del sistema
//! de archivos quedan en claro, así que se puede verificar y reconstruir sin la clave;
//! lo cifrado son el contenido y los nombres de las carpetas protegidas.

use blocksmith_io::endian::{le_u16, le_u32};
use blocksmith_io::BlockDevice;

use crate::{EncryptionInfo, SchemeKind};

const EXT4_MAGIC: u16 = 0xEF53;
/// Bit de `s_feature_incompat` que indica que hay carpetas cifradas.
const INCOMPAT_ENCRYPT: u32 = 0x10000;

/// Información si el volumen es ext4 con cifrado fscrypt activado.
pub fn probe(dev: &dyn BlockDevice) -> blocksmith_io::IoResult<Option<EncryptionInfo>> {
    if dev.len() < 2048 {
        return Ok(None);
    }
    let sb = dev.read_vec(1024, 1024)?;
    if le_u16(&sb, 56) != EXT4_MAGIC || le_u32(&sb, 0x60) & INCOMPAT_ENCRYPT == 0 {
        return Ok(None);
    }
    Ok(Some(EncryptionInfo {
        scheme: SchemeKind::Fscrypt,
        cipher: "cifrado por carpetas: los metadatos de ext4 están en claro".into(),
        header_ok: true,
        backup_headers_ok: true,
        protectors: vec![],
        uuid: None,
        label: None,
        keyslots: 0,
        data_offset: 0,
        copies: vec![],
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use blocksmith_io::MemoryDevice;

    fn sb(incompat: u32) -> Vec<u8> {
        let mut b = vec![0u8; 4096];
        b[1024 + 56..1024 + 58].copy_from_slice(&EXT4_MAGIC.to_le_bytes());
        b[1024 + 0x60..1024 + 0x64].copy_from_slice(&incompat.to_le_bytes());
        b
    }

    #[test]
    fn detects_the_encrypt_feature_only() {
        assert!(probe(&MemoryDevice::new(sb(0x102c2))).unwrap().is_some());
        assert!(probe(&MemoryDevice::new(sb(0x2c2))).unwrap().is_none());
        assert!(probe(&MemoryDevice::new(vec![0u8; 4096])).unwrap().is_none());
    }

    /// Con un volumen creado por mkfs.ext4 -O encrypt (si está instalado).
    #[test]
    fn detects_a_real_ext4_with_encryption() {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("ext4.img");
        std::fs::File::create(&img).unwrap().set_len(16 << 20).unwrap();
        let Ok(o) = std::process::Command::new("mkfs.ext4").args(["-q", "-O", "encrypt", "-F"]).arg(&img).output()
        else {
            return;
        };
        if !o.status.success() {
            return;
        }
        let dev = blocksmith_io::RawImage::open(&img).unwrap();
        assert_eq!(probe(&dev).unwrap().unwrap().scheme, SchemeKind::Fscrypt);
    }
}
