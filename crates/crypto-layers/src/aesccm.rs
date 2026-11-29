//! AES-CCM (RFC 3610) con nonce de 12 bytes y etiqueta de 16, sin datos asociados:
//! el modo con el que BitLocker protege sus claves.

use zeroize::Zeroizing;

use crate::cipher::Aes;
use crate::CryptoError;

const NONCE: usize = 12;
/// L = 15 - longitud del nonce: bytes del contador y de la longitud del mensaje.
const L: usize = 15 - NONCE;

fn ctr_block(nonce: &[u8; NONCE], i: u32) -> [u8; 16] {
    let mut a = [0u8; 16];
    a[0] = (L - 1) as u8;
    a[1..1 + NONCE].copy_from_slice(nonce);
    a[13..16].copy_from_slice(&i.to_be_bytes()[1..]);
    a
}

fn cbc_mac(aes: &Aes, nonce: &[u8; NONCE], plain: &[u8]) -> [u8; 16] {
    let mut x = [0u8; 16];
    // Flags: sin datos asociados, M' = (16 - 2) / 2, L' = L - 1.
    x[0] = (((16 - 2) / 2) << 3 | (L - 1)) as u8;
    x[1..1 + NONCE].copy_from_slice(nonce);
    x[13..16].copy_from_slice(&(plain.len() as u32).to_be_bytes()[1..]);
    aes.encrypt(&mut x);
    for block in plain.chunks(16) {
        x.iter_mut().zip(block).for_each(|(a, b)| *a ^= b);
        aes.encrypt(&mut x);
    }
    x
}

fn ctr(aes: &Aes, nonce: &[u8; NONCE], data: &mut [u8]) {
    for (i, block) in data.chunks_mut(16).enumerate() {
        let mut s = ctr_block(nonce, i as u32 + 1);
        aes.encrypt(&mut s);
        block.iter_mut().zip(s).for_each(|(a, b)| *a ^= b);
    }
}

/// Descifra y comprueba la etiqueta. `Err(WrongSecret)` si no coincide.
pub fn decrypt(key: &[u8], nonce: &[u8; NONCE], tag: &[u8], cipher: &[u8]) -> Result<Zeroizing<Vec<u8>>, CryptoError> {
    if cipher.len() >= 1 << 24 || tag.len() != 16 {
        return Err(CryptoError::BadHeader("bloque AES-CCM con tamaños no válidos".into()));
    }
    let aes = Aes::new(key)?;
    let mut plain = Zeroizing::new(cipher.to_vec());
    ctr(&aes, nonce, &mut plain);
    let mut expected = cbc_mac(&aes, nonce, &plain);
    let mut s0 = ctr_block(nonce, 0);
    aes.encrypt(&mut s0);
    expected.iter_mut().zip(s0).for_each(|(a, b)| *a ^= b);
    // Comparación sin cortocircuito.
    if expected.iter().zip(tag).fold(0u8, |acc, (a, b)| acc | (a ^ b)) != 0 {
        return Err(CryptoError::WrongSecret);
    }
    Ok(plain)
}

/// Cifra y devuelve (etiqueta, texto cifrado). Se usa para generar volúmenes de prueba.
pub fn encrypt(key: &[u8], nonce: &[u8; NONCE], plain: &[u8]) -> Result<([u8; 16], Vec<u8>), CryptoError> {
    let aes = Aes::new(key)?;
    let mut tag = cbc_mac(&aes, nonce, plain);
    let mut s0 = ctr_block(nonce, 0);
    aes.encrypt(&mut s0);
    tag.iter_mut().zip(s0).for_each(|(a, b)| *a ^= b);
    let mut out = plain.to_vec();
    ctr(&aes, nonce, &mut out);
    Ok((tag, out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    /// Vector calculado con la implementación AESCCM de la biblioteca `cryptography` de Python.
    #[test]
    fn matches_an_independent_implementation() {
        let key: Vec<u8> = (0..32).collect();
        let nonce: [u8; 12] = std::array::from_fn(|i| 100 + i as u8);
        let plain: Vec<u8> = (0..44).map(|i| (i * 7 % 256) as u8).collect();
        let (tag, ct) = encrypt(&key, &nonce, &plain).unwrap();
        assert_eq!(ct, hex("31e7a66e6a8ef2c22a8ed87dc53aef4cd385bb3d177535b8be2b7ce9052f9d508d59c63f7494014ce9ccef67"));
        assert_eq!(tag.to_vec(), hex("4076e2f3a3b666ae7cbf70aaec9e3d42"));
        assert_eq!(&decrypt(&key, &nonce, &tag, &ct).unwrap()[..], &plain[..]);
        let mut bad = ct.clone();
        bad[3] ^= 1;
        assert!(matches!(decrypt(&key, &nonce, &tag, &bad), Err(CryptoError::WrongSecret)));
    }
}
