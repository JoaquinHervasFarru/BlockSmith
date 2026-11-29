//! Vista descifrada de un volumen cifrado y cifrado de escrituras.
//!
//! La vista se describe con un mapa de tramos. LUKS usa uno solo (todo el volumen
//! cifrado a partir del inicio de los datos); BitLocker necesita varios: los primeros
//! sectores están reubicados, las zonas de metadatos se leen como ceros y, si el
//! cifrado quedó a medias, el final del volumen está en claro.

use std::collections::HashMap;
use std::sync::Arc;

use blocksmith_io::{BlockDevice, IoError, IoResult};
use zeroize::Zeroizing;

use crate::cipher::SectorCipher;
use crate::{CryptoError, SchemeKind};

/// Tramo del volumen descifrado. `logical` y `len` están alineados al sector de cifrado.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Extent {
    /// Datos cifrados guardados en `physical` (offset del dispositivo cifrado). El IV
    /// del primer sector usa el índice `iv_base`; los siguientes, los consecutivos.
    Crypt { logical: u64, len: u64, physical: u64, iv_base: u64 },
    /// Se lee como ceros (p. ej. las zonas de metadatos de BitLocker).
    Zero { logical: u64, len: u64 },
    /// Datos en claro en `physical` (cifrado a medias).
    Plain { logical: u64, len: u64, physical: u64 },
}

impl Extent {
    fn logical(&self) -> (u64, u64) {
        match self {
            Self::Crypt { logical, len, .. } | Self::Zero { logical, len } | Self::Plain { logical, len, .. } => {
                (*logical, *len)
            }
        }
    }
}

/// Escrituras de texto cifrado que corresponden a una escritura en claro: (offset, datos).
pub type CipherWrites = Vec<(u64, Vec<u8>)>;

/// Capa desbloqueada: cómo se forma la vista descifrada. La clave vive dentro de
/// `cipher` y se borra de memoria al soltar la última referencia.
#[derive(Debug, Clone)]
pub struct UnlockedLayer {
    pub scheme: SchemeKind,
    /// Inicio de los datos cifrados dentro del dispositivo cifrado (informativo).
    pub data_offset: u64,
    /// Tamaño del volumen descifrado (bytes, múltiplo del sector de cifrado).
    pub data_len: u64,
    pub cipher: Arc<SectorCipher>,
    /// Tramos ordenados y contiguos que cubren `0..data_len`.
    pub map: Arc<Vec<Extent>>,
}

impl UnlockedLayer {
    /// Capa de un solo tramo cifrado que empieza en `data_offset` (LUKS).
    pub fn contiguous(scheme: SchemeKind, data_offset: u64, data_len: u64, cipher: SectorCipher) -> Self {
        let map = vec![Extent::Crypt { logical: 0, len: data_len, physical: data_offset, iv_base: 0 }];
        Self { scheme, data_offset, data_len, cipher: Arc::new(cipher), map: Arc::new(map) }
    }

    /// Dispositivo que descifra al leer. `inner` es el dispositivo cifrado completo
    /// (por ejemplo, la partición), con la cabecera incluida.
    pub fn device<D: BlockDevice>(&self, inner: D) -> DecryptingDevice<D> {
        DecryptingDevice { inner, layer: self.clone() }
    }

    /// Tramos que cortan `[offset, end)`, con el trozo de cada uno.
    fn pieces(&self, offset: u64, end: u64) -> impl Iterator<Item = (&Extent, u64, u64)> {
        self.map.iter().filter_map(move |e| {
            let (l, n) = e.logical();
            let (from, to) = (offset.max(l), end.min(l + n));
            (from < to).then_some((e, from, to))
        })
    }

    /// Convierte escrituras en claro (offsets del volumen descifrado) en escrituras
    /// del texto cifrado equivalente (offsets del dispositivo cifrado), en el mismo
    /// orden: para cada escritura, una o varias (si cruza tramos). Cada una se amplía a
    /// sectores de cifrado completos; los bytes que no escribe se toman del contenido
    /// en ese momento, es decir, del original con las escrituras anteriores ya
    /// aplicadas. Así se conserva el orden de las fases.
    pub fn encrypt_writes(
        &self,
        inner: &dyn BlockDevice,
        writes: &[(u64, &[u8])],
    ) -> Result<Vec<CipherWrites>, CryptoError> {
        let ss = self.cipher.sector_size() as u64;
        // Contenido en claro de los sectores ya tocados, por offset físico.
        let mut shadow: HashMap<u64, Zeroizing<Vec<u8>>> = HashMap::new();
        let mut out = Vec::with_capacity(writes.len());
        for (offset, data) in writes {
            let end = offset
                .checked_add(data.len() as u64)
                .filter(|e| *e <= self.data_len)
                .ok_or(CryptoError::Io(IoError::OutOfBounds { offset: *offset, len: data.len() as u64 }))?;
            let mut parts = Vec::new();
            for (extent, from, to) in self.pieces(*offset, end) {
                let src = &data[(from - offset) as usize..(to - offset) as usize];
                match extent {
                    Extent::Zero { .. } => {
                        return Err(CryptoError::BadHeader(format!(
                            "la escritura en {from} cae en una zona reservada del cifrado"
                        )))
                    }
                    Extent::Plain { logical, physical, .. } => parts.push((physical + (from - logical), src.to_vec())),
                    Extent::Crypt { logical, physical, iv_base, .. } => {
                        let (first, last) = ((from - logical) / ss, (to - 1 - logical) / ss);
                        let mut run = Vec::with_capacity(((last - first + 1) * ss) as usize);
                        for s in first..=last {
                            let phys = physical + s * ss;
                            let mut plain = match shadow.remove(&phys) {
                                Some(p) => p,
                                None => {
                                    let mut p = Zeroizing::new(inner.read_vec(phys, ss as usize)?);
                                    self.cipher.decrypt_sector(iv_base + s, &mut p);
                                    p
                                }
                            };
                            let sec = logical + s * ss;
                            let (a, b) = (from.max(sec), to.min(sec + ss));
                            plain[(a - sec) as usize..(b - sec) as usize]
                                .copy_from_slice(&src[(a - from) as usize..(b - from) as usize]);
                            let mut ct = plain.to_vec();
                            self.cipher.encrypt_sector(iv_base + s, &mut ct);
                            run.extend_from_slice(&ct);
                            shadow.insert(phys, plain);
                        }
                        parts.push((physical + first * ss, run));
                    }
                }
            }
            out.push(parts);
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
        for (extent, from, to) in self.layer.pieces(offset, end) {
            let dst = &mut buf[(from - offset) as usize..(to - offset) as usize];
            match extent {
                Extent::Zero { .. } => dst.fill(0),
                Extent::Plain { logical, physical, .. } => {
                    self.inner.read_exact_at(physical + (from - logical), dst)?
                }
                Extent::Crypt { logical, physical, iv_base, .. } => {
                    let (first, last) = ((from - logical) / ss, (to - 1 - logical) / ss);
                    // Por tramos, para no reservar de golpe la memoria de lecturas muy grandes.
                    const CHUNK: u64 = 256;
                    let mut s = first;
                    while s <= last {
                        let n = (last - s + 1).min(CHUNK);
                        let mut tmp = Zeroizing::new(vec![0u8; (n * ss) as usize]);
                        self.inner.read_exact_at(physical + s * ss, &mut tmp)?;
                        self.layer.cipher.decrypt_area(iv_base + s, &mut tmp);
                        let (run_start, run_end) = (logical + s * ss, logical + (s + n) * ss);
                        let (a, b) = (from.max(run_start), to.min(run_end));
                        dst[(a - from) as usize..(b - from) as usize]
                            .copy_from_slice(&tmp[(a - run_start) as usize..(b - run_start) as usize]);
                        s += n;
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use blocksmith_io::MemoryDevice;

    fn cipher(ss: usize) -> SectorCipher {
        let key: Vec<u8> = (0..64).collect();
        SectorCipher::new("aes-xts-plain64", &key, ss, true, 0).unwrap()
    }

    fn layer(ss: usize) -> UnlockedLayer {
        UnlockedLayer::contiguous(SchemeKind::Luks2, 8192, 64 * 1024, cipher(ss))
    }

    /// Cifra `plain` como lo haría el esquema, con la cabecera delante.
    fn encrypted(l: &UnlockedLayer, plain: &[u8]) -> Vec<u8> {
        let mut ct = plain.to_vec();
        l.cipher.encrypt_area(0, &mut ct);
        let mut img = vec![0xEEu8; l.data_offset as usize];
        img.extend(ct);
        img
    }

    fn apply(img: &mut [u8], out: &[CipherWrites]) {
        for (o, d) in out.iter().flatten() {
            img[*o as usize..*o as usize + d.len()].copy_from_slice(d);
        }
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
            assert!(out.iter().flatten().all(|(o, d)| o % ss as u64 == 0 && d.len() % ss == 0));
            let mut patched = img.clone();
            apply(&mut patched, &out);
            let mut expected = plain.clone();
            for (o, d) in &writes {
                expected[*o as usize..*o as usize + d.len()].copy_from_slice(d);
            }
            assert_eq!(patched, encrypted(&l, &expected), "ss={ss}");
            // La cabecera no se toca nunca.
            assert!(patched[..l.data_offset as usize].iter().all(|b| *b == 0xEE));
        }
    }

    /// Mapa al estilo BitLocker: los dos primeros sectores reubicados al final, una
    /// zona de ceros y un tramo final en claro.
    #[test]
    fn mapped_layers_read_and_write_through_every_kind_of_extent() {
        let ss = 512u64;
        let total = 16 * ss;
        let map = vec![
            Extent::Crypt { logical: 0, len: 2 * ss, physical: 12 * ss, iv_base: 12 },
            Extent::Crypt { logical: 2 * ss, len: 4 * ss, physical: 2 * ss, iv_base: 2 },
            Extent::Zero { logical: 6 * ss, len: 2 * ss },
            Extent::Crypt { logical: 8 * ss, len: 4 * ss, physical: 8 * ss, iv_base: 8 },
            Extent::Plain { logical: 12 * ss, len: 4 * ss, physical: 14 * ss },
        ];
        let l = UnlockedLayer {
            scheme: SchemeKind::Bitlocker,
            data_offset: 0,
            data_len: total,
            cipher: Arc::new(cipher(512)),
            map: Arc::new(map),
        };
        let plain: Vec<u8> = (0..total as usize).map(|i| (i % 251) as u8).collect();
        // Imagen física construida a mano según el mapa (con 2 sectores más al final).
        let mut img = vec![0x99u8; (total + 2 * ss) as usize];
        let mut put = |phys: u64, logical: u64, n: u64, iv: Option<u64>| {
            let mut b = plain[logical as usize..(logical + n * ss) as usize].to_vec();
            if let Some(iv) = iv {
                l.cipher.encrypt_area(iv, &mut b);
            }
            img[phys as usize..(phys + n * ss) as usize].copy_from_slice(&b);
        };
        put(12 * ss, 0, 2, Some(12));
        put(2 * ss, 2 * ss, 4, Some(2));
        put(8 * ss, 8 * ss, 4, Some(8));
        put(14 * ss, 12 * ss, 4, None);
        let dev = l.device(MemoryDevice::new(img.clone()));
        let got = dev.read_vec(0, total as usize).unwrap();
        let mut expected = plain.clone();
        expected[(6 * ss) as usize..(8 * ss) as usize].fill(0);
        assert_eq!(got, expected);

        // Una escritura que cruza los dos primeros tramos y otra en la zona en claro.
        let w1 = vec![7u8; 1000];
        let w2 = vec![8u8; 300];
        let out = l.encrypt_writes(&MemoryDevice::new(img.clone()), &[(900, &w1), (13 * ss + 10, &w2)]).unwrap();
        assert_eq!(out[0].len(), 2, "una escritura por tramo");
        let mut patched = img.clone();
        apply(&mut patched, &out);
        let after = l.device(MemoryDevice::new(patched)).read_vec(0, total as usize).unwrap();
        expected[900..1900].copy_from_slice(&w1);
        expected[(13 * ss + 10) as usize..(13 * ss + 310) as usize].copy_from_slice(&w2);
        assert_eq!(after, expected);
        // Escribir en una zona reservada es un error.
        assert!(l.encrypt_writes(&MemoryDevice::new(img), &[(6 * ss, &w2)]).is_err());
    }
}
