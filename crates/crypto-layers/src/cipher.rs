//! Cifrado por sectores al estilo dm-crypt: `aes-xts-plain64`, `aes-xts-plain`,
//! `aes-cbc-essiv:sha256`, `aes-cbc-plain64` y `aes-cbc-plain`.
//!
//! El vector de inicialización de cada sector se calcula a partir de su número. Ese
//! número se cuenta en sectores de 512 bytes, o en sectores del tamaño del cifrado si
//! el esquema lo indica (`large_iv`, como LUKS2 con sectores de 4096 bytes).

use aes::cipher::{generic_array::GenericArray, BlockDecrypt, BlockEncrypt, KeyInit};
use aes::{Aes128, Aes192, Aes256};
use sha2::{Digest, Sha256};
use xts_mode::Xts128;
use zeroize::Zeroizing;

use crate::CryptoError;

pub(crate) enum Aes {
    A128(Aes128),
    A192(Aes192),
    A256(Aes256),
}

impl Aes {
    pub(crate) fn new(key: &[u8]) -> Result<Self, CryptoError> {
        Ok(match key.len() {
            16 => Self::A128(Aes128::new(GenericArray::from_slice(key))),
            24 => Self::A192(Aes192::new(GenericArray::from_slice(key))),
            32 => Self::A256(Aes256::new(GenericArray::from_slice(key))),
            n => return Err(CryptoError::BadHeader(format!("clave AES de {n} bytes"))),
        })
    }
    pub(crate) fn encrypt(&self, b: &mut [u8]) {
        let b = GenericArray::from_mut_slice(b);
        match self {
            Self::A128(c) => c.encrypt_block(b),
            Self::A192(c) => c.encrypt_block(b),
            Self::A256(c) => c.encrypt_block(b),
        }
    }
    fn decrypt(&self, b: &mut [u8]) {
        let b = GenericArray::from_mut_slice(b);
        match self {
            Self::A128(c) => c.decrypt_block(b),
            Self::A192(c) => c.decrypt_block(b),
            Self::A256(c) => c.decrypt_block(b),
        }
    }
}

enum Xts {
    A128(Box<Xts128<Aes128>>),
    A256(Box<Xts128<Aes256>>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IvMode {
    /// Número de sector de 64 bits, little endian.
    Plain64,
    /// Número de sector truncado a 32 bits.
    Plain,
    /// AES(sha256(clave), número de sector de 64 bits).
    Essiv,
    /// AES(clave, offset en bytes del sector): «encrypted byte-offset IV» de BitLocker.
    Eboiv,
}

enum Mode {
    Xts(Xts),
    Cbc { aes: Box<Aes>, essiv: Option<Box<Aes>> },
}

/// Cifrado de un área de sectores con una clave de volumen.
pub struct SectorCipher {
    mode: Mode,
    iv: IvMode,
    sector_size: usize,
    /// El IV cuenta sectores de `sector_size` en vez de sectores de 512 bytes.
    large_iv: bool,
    /// Desplazamiento que se suma al número de sector (iv_tweak de LUKS2).
    iv_offset: u64,
    spec: String,
}

impl std::fmt::Debug for SectorCipher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SectorCipher").field("spec", &self.spec).field("sector_size", &self.sector_size).finish()
    }
}

impl SectorCipher {
    /// `spec` es el cifrado en notación de dm-crypt sin la parte de la clave, p. ej.
    /// `aes-xts-plain64` o `aes-cbc-essiv:sha256`.
    pub fn new(
        spec: &str,
        key: &[u8],
        sector_size: usize,
        large_iv: bool,
        iv_offset: u64,
    ) -> Result<Self, CryptoError> {
        let norm = spec.to_ascii_lowercase();
        let unsupported = || CryptoError::Unsupported("cifrado no soportado (se admite AES en modo XTS o CBC)");
        let rest = norm.strip_prefix("aes-").ok_or_else(unsupported)?;
        let (chain, iv) = rest.split_once('-').ok_or_else(unsupported)?;
        let iv = match iv {
            "plain64" => IvMode::Plain64,
            "plain" => IvMode::Plain,
            "essiv:sha256" => IvMode::Essiv,
            "eboiv" => IvMode::Eboiv,
            _ => return Err(unsupported()),
        };
        if !(512..=4096).contains(&sector_size) || !sector_size.is_power_of_two() {
            return Err(CryptoError::BadHeader(format!("tamaño de sector de cifrado no válido ({sector_size})")));
        }
        let mode = match (chain, iv) {
            ("xts", IvMode::Plain64 | IvMode::Plain) => {
                let (k1, k2) = key.split_at(key.len() / 2);
                Mode::Xts(match key.len() {
                    32 => Xts::A128(Box::new(Xts128::new(Aes128::new(k1.into()), Aes128::new(k2.into())))),
                    64 => Xts::A256(Box::new(Xts128::new(Aes256::new(k1.into()), Aes256::new(k2.into())))),
                    n => return Err(CryptoError::BadHeader(format!("clave XTS de {n} bytes"))),
                })
            }
            ("cbc", _) => {
                let essiv = match iv {
                    IvMode::Essiv => Some(Box::new(Aes::new(&Zeroizing::new(Sha256::digest(key).to_vec()))?)),
                    IvMode::Eboiv => Some(Box::new(Aes::new(key)?)),
                    _ => None,
                };
                Mode::Cbc { aes: Box::new(Aes::new(key)?), essiv }
            }
            _ => return Err(unsupported()),
        };
        Ok(Self { mode, iv, sector_size, large_iv, iv_offset, spec: norm })
    }

    pub fn sector_size(&self) -> usize {
        self.sector_size
    }

    pub fn spec(&self) -> &str {
        &self.spec
    }

    /// Número que entra en el IV para el sector `index` del área (en unidades de `sector_size`).
    fn iv_number(&self, index: u64) -> u64 {
        let n = if self.large_iv { index } else { index * (self.sector_size as u64 / 512) };
        n.wrapping_add(self.iv_offset)
    }

    fn iv(&self, index: u64) -> [u8; 16] {
        let n = self.iv_number(index);
        let mut iv = [0u8; 16];
        match self.iv {
            IvMode::Plain64 | IvMode::Essiv => iv[..8].copy_from_slice(&n.to_le_bytes()),
            IvMode::Plain => iv[..4].copy_from_slice(&(n as u32).to_le_bytes()),
            // Offset en bytes del sector dentro del área.
            IvMode::Eboiv => iv[..8].copy_from_slice(&(index * self.sector_size as u64).to_le_bytes()),
        }
        if let (IvMode::Essiv | IvMode::Eboiv, Mode::Cbc { essiv: Some(e), .. }) = (self.iv, &self.mode) {
            e.encrypt(&mut iv);
        }
        iv
    }

    /// Descifra en sitio un sector completo (`buf.len() == sector_size`).
    pub fn decrypt_sector(&self, index: u64, buf: &mut [u8]) {
        debug_assert_eq!(buf.len(), self.sector_size);
        let iv = self.iv(index);
        match &self.mode {
            Mode::Xts(Xts::A128(x)) => x.decrypt_sector(buf, iv),
            Mode::Xts(Xts::A256(x)) => x.decrypt_sector(buf, iv),
            Mode::Cbc { aes, .. } => {
                let mut prev = iv;
                for block in buf.as_chunks_mut::<16>().0 {
                    let mut ct = [0u8; 16];
                    ct.copy_from_slice(block);
                    aes.decrypt(block);
                    block.iter_mut().zip(prev).for_each(|(b, p)| *b ^= p);
                    prev = ct;
                }
            }
        }
    }

    /// Cifra en sitio un sector completo.
    pub fn encrypt_sector(&self, index: u64, buf: &mut [u8]) {
        debug_assert_eq!(buf.len(), self.sector_size);
        let iv = self.iv(index);
        match &self.mode {
            Mode::Xts(Xts::A128(x)) => x.encrypt_sector(buf, iv),
            Mode::Xts(Xts::A256(x)) => x.encrypt_sector(buf, iv),
            Mode::Cbc { aes, .. } => {
                let mut prev = iv;
                for block in buf.as_chunks_mut::<16>().0 {
                    block.iter_mut().zip(prev).for_each(|(b, p)| *b ^= p);
                    aes.encrypt(block);
                    prev.copy_from_slice(block);
                }
            }
        }
    }

    /// Descifra en sitio varios sectores consecutivos que empiezan en `first`.
    pub fn decrypt_area(&self, first: u64, buf: &mut [u8]) {
        for (i, s) in buf.chunks_exact_mut(self.sector_size).enumerate() {
            self.decrypt_sector(first + i as u64, s);
        }
    }

    /// Cifra en sitio varios sectores consecutivos que empiezan en `first`.
    pub fn encrypt_area(&self, first: u64, buf: &mut [u8]) {
        for (i, s) in buf.chunks_exact_mut(self.sector_size).enumerate() {
            self.encrypt_sector(first + i as u64, s);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    /// IEEE 1619-2007, vector 4 (XTS-AES-128, unidad de datos 0, 512 bytes): los
    /// 512 bytes de entrada son 00 01 02 … ff 00 01 … ff.
    #[test]
    fn xts_aes128_ieee1619_vector4() {
        let key = hex("2718281828459045235360287471352631415926535897932384626433832795");
        let c = SectorCipher::new("aes-xts-plain64", &key, 512, false, 0).unwrap();
        let mut buf: Vec<u8> = (0..512).map(|i| i as u8).collect();
        c.encrypt_sector(0, &mut buf);
        assert_eq!(&buf[..16], &hex("27a7479befa1d476489f308cd4cfa6e2")[..]);
        assert_eq!(&buf[496..], &hex("0a282df920147beabe421ee5319d0568")[..]);
        c.decrypt_sector(0, &mut buf);
        assert!(buf.iter().enumerate().all(|(i, b)| *b == i as u8));
    }

    #[test]
    fn roundtrip_every_mode_and_iv_numbering() {
        let key64: Vec<u8> = (0..64).collect();
        let key32: Vec<u8> = (100..132).collect();
        for (spec, key, ss, large) in [
            ("aes-xts-plain64", &key64, 512, false),
            ("aes-xts-plain64", &key32, 4096, true),
            ("aes-xts-plain", &key64, 4096, false),
            ("aes-cbc-essiv:sha256", &key32, 512, false),
            ("aes-cbc-plain64", &key32[..16].to_vec(), 512, false),
        ] {
            let c = SectorCipher::new(spec, key, ss, large, 0).unwrap();
            let plain: Vec<u8> = (0..ss * 3).map(|i| (i * 7 % 251) as u8).collect();
            let mut buf = plain.clone();
            c.encrypt_area(5, &mut buf);
            assert_ne!(buf, plain, "{spec}");
            // Cada sector depende de su número.
            assert_ne!(buf[..ss], buf[ss..2 * ss]);
            c.decrypt_area(5, &mut buf);
            assert_eq!(buf, plain, "{spec}");
        }
        // Con sectores de 4096 y IV en unidades de 512, el sector 1 usa el IV 8.
        let small = SectorCipher::new("aes-xts-plain64", &key64, 4096, false, 0).unwrap();
        assert_eq!(small.iv_number(1), 8);
        let large = SectorCipher::new("aes-xts-plain64", &key64, 4096, true, 3).unwrap();
        assert_eq!(large.iv_number(1), 4);
    }

    #[test]
    fn rejects_unknown_ciphers() {
        let k = [0u8; 64];
        assert!(SectorCipher::new("twofish-xts-plain64", &k, 512, false, 0).is_err());
        assert!(SectorCipher::new("aes-ecb", &k, 512, false, 0).is_err());
        assert!(SectorCipher::new("aes-xts-plain64", &k[..48], 512, false, 0).is_err());
        assert!(SectorCipher::new("aes-xts-plain64", &k, 1000, false, 0).is_err());
    }
}
