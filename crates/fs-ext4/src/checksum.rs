//! Sumas de comprobación de ext4: CRC32C «en bruto» (sin la inversión inicial y final
//! del CRC estándar) para metadata_csum, y CRC16 para los descriptores con gdt_csum.

/// CRC32C tal como lo usa ext4: `crc32c_le(seed, data)` del kernel.
pub fn crc32c(seed: u32, data: &[u8]) -> u32 {
    !crc32c::crc32c_append(!seed, data)
}

/// CRC16 (polinomio 0x8005 reflejado) de los descriptores de grupo sin metadata_csum.
pub fn crc16(mut crc: u16, data: &[u8]) -> u16 {
    for &b in data {
        crc ^= b as u16;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xA001 } else { crc >> 1 };
        }
    }
    crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32c_matches_the_kernel_convention() {
        // crc32c_le(~0, "123456789") del kernel = !CRC32C estándar (0xE3069283).
        assert_eq!(crc32c(!0, b"123456789"), !0xE306_9283);
        // Encadenar es lo mismo que calcular de una vez.
        assert_eq!(crc32c(crc32c(!0, b"1234"), b"56789"), crc32c(!0, b"123456789"));
    }

    #[test]
    fn crc16_known_value() {
        // CRC-16/ARC de "123456789" con valor inicial 0 = 0xBB3D.
        assert_eq!(crc16(0, b"123456789"), 0xBB3D);
    }
}
