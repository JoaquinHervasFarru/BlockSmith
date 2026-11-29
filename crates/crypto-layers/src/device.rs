//! Vista descifrada de un volumen cifrado y cifrado de escrituras.

use std::collections::HashMap;
use std::sync::Arc;

use blocksmith_io::{BlockDevice, IoError, IoResult};
use zeroize::Zeroizing;

use crate::cipher::SectorCipher;
use crate::{CryptoError, SchemeKind};

/// Capa desbloqueada: dónde están los datos cifrados y con qué se descifran. La clave
/// vive dentro de `cipher` y se borra de memoria al soltar la última referencia.
#[derive(Debug, Clone)]
pub struct UnlockedLayer {
    pub scheme: SchemeKind,
    /// Inicio de los datos cifrados dentro del dispositivo cifrado (bytes).
    pub data_offset: u64,
    /// Tamaño del volumen descifrado (bytes, múltiplo del sector de cifrado).
    pub data_len: u64,
    pub cipher: Arc<SectorCipher>,
}

impl UnlockedLayer {
    /// Dispositivo que descifra al leer. `inner` es el dispositivo cifrado completo
    /// (por ejemplo, la partición), con la cabecera incluida.
    pub fn device<D: BlockDevice>(&self, inner: D) -> DecryptingDevice<D> {
        DecryptingDevice { inner, layer: self.clone() }
    }

    /// Convierte escrituras en claro (offsets del volumen descifrado) en escrituras
    /// del texto cifrado equivalente (offsets del dispositivo cifrado), en el mismo
    /// orden. Cada una se amplía a sectores de cifrado completos; los bytes que no
    /// escribe se toman del contenido en ese momento, es decir, del original con las
    /// escrituras anteriores ya aplicadas. Así se conserva el orden de las fases.
    pub fn encrypt_writes(
        &self,
        inner: &dyn BlockDevice,
        writes: &[(u64, &[u8])],
    ) -> Result<Vec<(u64, Vec<u8>)>, CryptoError> {
        let ss = self.cipher.sector_size() as u64;
        let mut shadow: HashMap<u64, Zeroizing<Vec<u8>>> = HashMap::new();
        let mut out = Vec::with_capacity(writes.len());
        for (offset, data) in writes {
            let end = offset
                .checked_add(data.len() as u64)
                .filter(|e| *e <= self.data_len)
                .ok_or(CryptoError::Io(IoError::OutOfBounds { offset: *offset, len: data.len() as u64 }))?;
            if data.is_empty() {
                continue;
            }
            let (first, last) = (offset / ss, (end - 1) / ss);
            let mut cipher_run = Vec::with_capacity(((last - first + 1) * ss) as usize);
            for s in first..=last {
                let plain = match shadow.remove(&s) {
                    Some(p) => p,
                    None => {
                        let mut p = Zeroizing::new(inner.read_vec(self.data_offset + s * ss, ss as usize)?);
                        self.cipher.decrypt_sector(s, &mut p);
                        p
                    }
                };
                let mut plain = plain;
                let (sec_start, sec_end) = (s * ss, (s + 1) * ss);
                let (from, to) = ((*offset).max(sec_start), end.min(sec_end));
                plain[(from - sec_start) as usize..(to - sec_start) as usize]
                    .copy_from_slice(&data[(from - offset) as usize..(to - offset) as usize]);
                let mut ct = plain.to_vec();
                self.cipher.encrypt_sector(s, &mut ct);
                cipher_run.extend_from_slice(&ct);
                shadow.insert(s, plain);
            }
            out.push((self.data_offset + first * ss, cipher_run));
        }
        Ok(out)
    }
}

/// Dispositivo que descifra al leer, sector a sector.
pub struct DecryptingDevice<D: BlockDevice> {
    inner: D,
    layer: UnlockedLayer,
}

impl<D: BlockDevice> DecryptingDevice<D> {
    pub fn layer(&self) -> &UnlockedLayer {
        &self.layer
    }
}

impl<D: BlockDevice> BlockDevice for DecryptingDevice<D> {
    fn len(&self) -> u64 {
        self.layer.data_len
    }

    fn sector_size(&self) -> u32 {
        self.layer.cipher.sector_size() as u32
    }

    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> IoResult<()> {
        if buf.is_empty() {
            return Ok(());
        }
        let end = offset
            .checked_add(buf.len() as u64)
            .filter(|e| *e <= self.layer.data_len)
            .ok_or(IoError::OutOfBounds { offset, len: buf.len() as u64 })?;
        let ss = self.layer.cipher.sector_size() as u64;
        let (first, last) = (offset / ss, (end - 1) / ss);
        // Por tramos, para no reservar de golpe la memoria de lecturas muy grandes.
        const CHUNK: u64 = 256;
        let mut s = first;
        while s <= last {
            let n = (last - s + 1).min(CHUNK);
            let mut tmp = Zeroizing::new(vec![0u8; (n * ss) as usize]);
            self.inner.read_exact_at(self.layer.data_offset + s * ss, &mut tmp)?;
            self.layer.cipher.decrypt_area(s, &mut tmp);
            let (run_start, run_end) = (s * ss, (s + n) * ss);
            let (from, to) = (offset.max(run_start), end.min(run_end));
            buf[(from - offset) as usize..(to - offset) as usize]
                .copy_from_slice(&tmp[(from - run_start) as usize..(to - run_start) as usize]);
            s += n;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use blocksmith_io::MemoryDevice;

    fn layer(ss: usize) -> UnlockedLayer {
        let key: Vec<u8> = (0..64).collect();
        UnlockedLayer {
            scheme: SchemeKind::Luks2,
            data_offset: 8192,
            data_len: 64 * 1024,
            cipher: Arc::new(SectorCipher::new("aes-xts-plain64", &key, ss, true, 0).unwrap()),
        }
    }

    /// Cifra `plain` como lo haría el esquema, con la cabecera delante.
    fn encrypted(l: &UnlockedLayer, plain: &[u8]) -> Vec<u8> {
        let mut ct = plain.to_vec();
        l.cipher.encrypt_area(0, &mut ct);
        let mut img = vec![0xEEu8; l.data_offset as usize];
        img.extend(ct);
        img
    }

    #[test]
    fn reads_at_any_offset_and_length() {
        for ss in [512, 4096] {
            let l = layer(ss);
            let plain: Vec<u8> = (0..l.data_len as usize).map(|i| (i * 13 % 241) as u8).collect();
            let dev = l.device(MemoryDevice::new(encrypted(&l, &plain)));
            assert_eq!(dev.len(), l.data_len);
            for (off, len) in [(0usize, 1usize), (1, 511), (500, 9000), (4095, 2), (60_000, 5536)] {
                assert_eq!(dev.read_vec(off as u64, len).unwrap(), &plain[off..off + len], "ss={ss} {off}+{len}");
            }
            assert!(dev.read_vec(l.data_len - 1, 2).is_err());
        }
    }

    #[test]
    fn encrypted_writes_match_reencrypting_the_new_plaintext() {
        for ss in [512, 4096] {
            let l = layer(ss);
            let plain: Vec<u8> = (0..l.data_len as usize).map(|i| (i % 199) as u8).collect();
            let img = encrypted(&l, &plain);
            let src = MemoryDevice::new(img.clone());
            // Escrituras parciales y solapadas: la segunda pisa parte de la primera.
            let writes: Vec<(u64, Vec<u8>)> =
                vec![(1024, vec![1u8; 512]), (1200, vec![2u8; 100]), (40_000, vec![3u8; 9000])];
            let refs: Vec<(u64, &[u8])> = writes.iter().map(|(o, d)| (*o, d.as_slice())).collect();
            let out = l.encrypt_writes(&src, &refs).unwrap();
            assert_eq!(out.len(), 3);
            let mut patched = img.clone();
            for (o, d) in &out {
                assert_eq!(o % ss as u64, 0);
                assert_eq!(d.len() % ss, 0);
                patched[*o as usize..*o as usize + d.len()].copy_from_slice(d);
            }
            let mut expected = plain.clone();
            for (o, d) in &writes {
                expected[*o as usize..*o as usize + d.len()].copy_from_slice(d);
            }
            assert_eq!(patched, encrypted(&l, &expected), "ss={ss}");
            // La cabecera no se toca nunca.
            assert!(patched[..l.data_offset as usize].iter().all(|b| *b == 0xEE));
        }
    }
}
