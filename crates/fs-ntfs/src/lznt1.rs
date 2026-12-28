//! Descompresión LZNT1, la de los archivos comprimidos de NTFS, según la especificación
//! pública de Microsoft [MS-XCA] (sección 2.5): bloques de hasta 4096 bytes, cada uno
//! con una cabecera de 16 bits; los comprimidos alternan bytes de banderas con literales
//! y referencias a lo ya descomprimido dentro del mismo bloque.

/// Descomprime `src` en, como mucho, `max` bytes.
pub fn decompress(src: &[u8], max: usize) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(max);
    let mut p = 0usize;
    while p + 2 <= src.len() && out.len() < max {
        let h = u16::from_le_bytes([src[p], src[p + 1]]);
        if h == 0 {
            break;
        }
        let size = (h & 0x0FFF) as usize + 1;
        let compressed = h & 0x8000 != 0;
        p += 2;
        if p + size > src.len() {
            return Err("bloque comprimido cortado".into());
        }
        let chunk = &src[p..p + size];
        p += size;
        let start = out.len();
        if !compressed {
            out.extend_from_slice(chunk);
            continue;
        }
        let mut q = 0usize;
        while q < chunk.len() {
            let flags = chunk[q];
            q += 1;
            for bit in 0..8 {
                if q >= chunk.len() {
                    break;
                }
                if flags & (1 << bit) == 0 {
                    out.push(chunk[q]);
                    q += 1;
                    continue;
                }
                if q + 2 > chunk.len() {
                    return Err("referencia cortada".into());
                }
                let token = u16::from_le_bytes([chunk[q], chunk[q + 1]]) as usize;
                q += 2;
                let pos = out.len() - start;
                if pos == 0 {
                    return Err("referencia al principio de un bloque".into());
                }
                // Cuantos más bytes lleva el bloque, más bits para el desplazamiento.
                let (mut len_mask, mut shift) = (0x0FFFusize, 12u32);
                let mut i = pos - 1;
                while i >= 0x10 {
                    len_mask >>= 1;
                    shift -= 1;
                    i >>= 1;
                }
                let len = (token & len_mask) + 3;
                let off = (token >> shift) + 1;
                if off > pos {
                    return Err("referencia antes del principio del bloque".into());
                }
                for _ in 0..len {
                    let b = out[out.len() - off];
                    out.push(b);
                }
            }
        }
        if out.len() - start > 4096 {
            return Err("bloque descomprimido de más de 4096 bytes".into());
        }
    }
    out.truncate(max);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_and_backreference() {
        // «abcabcabc»: tres literales y una referencia de 6 bytes a 3 atrás.
        // Banderas 0b1000 (el cuarto elemento es referencia). Con pos = 3, la longitud
        // ocupa 12 bits: token = ((3-1) << 12) | (6-3).
        let token: u16 = (2 << 12) | 3;
        let mut chunk = vec![0b0000_1000, b'a', b'b', b'c'];
        chunk.extend_from_slice(&token.to_le_bytes());
        let h: u16 = 0xB000 | (chunk.len() as u16 - 1);
        let mut src = h.to_le_bytes().to_vec();
        src.extend(chunk);
        assert_eq!(decompress(&src, 100).unwrap(), b"abcabcabc");
    }
}
