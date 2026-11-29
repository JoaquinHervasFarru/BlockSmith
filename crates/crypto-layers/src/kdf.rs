//! Funciones hash, derivación de claves (PBKDF2, Argon2) y división antiforense (AF)
//! de LUKS.

use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};
use zeroize::Zeroizing;

use crate::CryptoError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HashAlg {
    Sha1,
    Sha256,
    Sha512,
}

impl HashAlg {
    pub fn parse(name: &str) -> Result<Self, CryptoError> {
        match name.trim_end_matches('\0').to_ascii_lowercase().as_str() {
            "sha1" => Ok(Self::Sha1),
            "sha256" => Ok(Self::Sha256),
            "sha512" => Ok(Self::Sha512),
            _ => Err(CryptoError::Unsupported("función hash no soportada (se admiten sha1, sha256 y sha512)")),
        }
    }

    pub fn output_len(self) -> usize {
        match self {
            Self::Sha1 => 20,
            Self::Sha256 => 32,
            Self::Sha512 => 64,
        }
    }

    fn digest(self, parts: &[&[u8]]) -> Vec<u8> {
        fn run<D: Digest>(parts: &[&[u8]]) -> Vec<u8> {
            let mut h = D::new();
            parts.iter().for_each(|p| h.update(p));
            h.finalize().to_vec()
        }
        match self {
            Self::Sha1 => run::<Sha1>(parts),
            Self::Sha256 => run::<Sha256>(parts),
            Self::Sha512 => run::<Sha512>(parts),
        }
    }

    pub fn pbkdf2(self, password: &[u8], salt: &[u8], iterations: u32, out: &mut [u8]) {
        match self {
            Self::Sha1 => pbkdf2::pbkdf2_hmac::<Sha1>(password, salt, iterations, out),
            Self::Sha256 => pbkdf2::pbkdf2_hmac::<Sha256>(password, salt, iterations, out),
            Self::Sha512 => pbkdf2::pbkdf2_hmac::<Sha512>(password, salt, iterations, out),
        }
    }
}

/// Parámetros de derivación de un keyslot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kdf {
    Pbkdf2 {
        hash: HashAlg,
        iterations: u32,
        salt: Vec<u8>,
    },
    /// Argon2i o Argon2id (versión 1.3). `memory_kib`, `time` (iteraciones) y `cpus`.
    Argon2 {
        id: bool,
        time: u32,
        memory_kib: u32,
        cpus: u32,
        salt: Vec<u8>,
    },
}

/// Memoria máxima que se acepta para Argon2 (4 GiB), para no agotar el equipo con
/// una cabecera manipulada.
const MAX_ARGON2_KIB: u32 = 4 * 1024 * 1024;

impl Kdf {
    pub fn derive(&self, password: &[u8], len: usize) -> Result<Zeroizing<Vec<u8>>, CryptoError> {
        let mut out = Zeroizing::new(vec![0u8; len]);
        match self {
            Self::Pbkdf2 { hash, iterations, salt } => hash.pbkdf2(password, salt, *iterations, &mut out),
            Self::Argon2 { id, time, memory_kib, cpus, salt } => {
                if *memory_kib > MAX_ARGON2_KIB {
                    return Err(CryptoError::BadHeader(format!("Argon2 pide {memory_kib} KiB de memoria")));
                }
                let params = argon2::Params::new(*memory_kib, *time, *cpus, Some(len))
                    .map_err(|e| CryptoError::BadHeader(format!("parámetros de Argon2 no válidos: {e}")))?;
                let alg = if *id { argon2::Algorithm::Argon2id } else { argon2::Algorithm::Argon2i };
                argon2::Argon2::new(alg, argon2::Version::V0x13, params)
                    .hash_password_into(password, salt, &mut out)
                    .map_err(|e| CryptoError::BadHeader(format!("Argon2: {e}")))?;
            }
        }
        Ok(out)
    }
}

/// Difusión de AF: cada bloque del tamaño del hash se sustituye por
/// hash(índice big endian ‖ bloque); el último bloque puede ser parcial.
fn diffuse(hash: HashAlg, buf: &mut [u8]) {
    let n = hash.output_len();
    for (i, block) in buf.chunks_mut(n).enumerate() {
        let d = hash.digest(&[&(i as u32).to_be_bytes(), block]);
        let len = block.len();
        block.copy_from_slice(&d[..len]);
    }
}

/// Reúne la clave a partir del material dividido en `stripes` franjas (AF-merge).
pub fn af_merge(material: &[u8], key_len: usize, stripes: usize, hash: HashAlg) -> Zeroizing<Vec<u8>> {
    let mut d = Zeroizing::new(vec![0u8; key_len]);
    for s in 0..stripes {
        let stripe = &material[s * key_len..(s + 1) * key_len];
        d.iter_mut().zip(stripe).for_each(|(a, b)| *a ^= b);
        if s + 1 < stripes {
            diffuse(hash, &mut d);
        }
    }
    d
}

/// Divide una clave en `stripes` franjas (AF-split), con franjas aleatorias dadas.
/// Solo se usa en pruebas para comprobar que `af_merge` es su inversa.
#[cfg(test)]
pub fn af_split(key: &[u8], random: &[u8], stripes: usize, hash: HashAlg) -> Vec<u8> {
    let n = key.len();
    let mut out = random[..n * (stripes - 1)].to_vec();
    let mut d = vec![0u8; n];
    for s in 0..stripes - 1 {
        d.iter_mut().zip(&out[s * n..(s + 1) * n]).for_each(|(a, b)| *a ^= b);
        diffuse(hash, &mut d);
    }
    out.extend(d.iter().zip(key).map(|(a, b)| a ^ b));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn af_merge_inverts_split() {
        for hash in [HashAlg::Sha1, HashAlg::Sha256, HashAlg::Sha512] {
            let key: Vec<u8> = (0..64).map(|i| i as u8 ^ 0x5a).collect();
            let random: Vec<u8> = (0..64 * 4000).map(|i| (i * 31 % 253) as u8).collect();
            let split = af_split(&key, &random, 4000, hash);
            assert_eq!(&af_merge(&split, 64, 4000, hash)[..], &key[..]);
        }
    }

    /// RFC 6070, PBKDF2-HMAC-SHA1, 4096 iteraciones.
    #[test]
    fn pbkdf2_sha1_rfc6070() {
        let mut out = [0u8; 20];
        HashAlg::Sha1.pbkdf2(b"password", b"salt", 4096, &mut out);
        let hex: String = out.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, "4b007901b765489abead49d926f721d065a429c1");
    }

    #[test]
    fn hash_names() {
        assert_eq!(HashAlg::parse("SHA256\0\0").unwrap(), HashAlg::Sha256);
        assert!(HashAlg::parse("whirlpool").is_err());
    }
}
