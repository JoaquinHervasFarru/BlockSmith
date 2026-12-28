//! Runlists («mapping pairs»): tramos de clústeres de un atributo no residente.

/// Tramo de clústeres virtuales (`vcn`) con su posición física (`lcn`), o disperso.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Run {
    pub vcn: u64,
    pub lcn: Option<u64>,
    pub len: u64,
}

/// Decodifica una runlist que empieza en el clúster virtual `start_vcn`.
pub fn decode(b: &[u8], start_vcn: u64) -> Result<Vec<Run>, String> {
    let mut out = Vec::new();
    let (mut p, mut lcn, mut vcn) = (0usize, 0i64, start_vcn);
    while p < b.len() && b[p] != 0 {
        let (ls, os) = ((b[p] & 0x0F) as usize, (b[p] >> 4) as usize);
        p += 1;
        if ls == 0 || ls > 8 || os > 8 || p + ls + os > b.len() {
            return Err(format!("cabecera de tramo no válida en el byte {}", p - 1));
        }
        let mut len = 0u64;
        for i in 0..ls {
            len |= (b[p + i] as u64) << (8 * i);
        }
        // La longitud también va con signo: con el bit alto del último byte sería negativa.
        if len == 0 || b[p + ls - 1] & 0x80 != 0 {
            return Err(format!("tramo de longitud no válida en el byte {}", p - 1));
        }
        p += ls;
        let run_lcn = if os == 0 {
            None
        } else {
            let mut off = 0i64;
            for i in 0..os {
                off |= (b[p + i] as i64) << (8 * i);
            }
            // Extensión de signo del último byte.
            if os < 8 && b[p + os - 1] & 0x80 != 0 {
                off |= -1i64 << (8 * os);
            }
            p += os;
            lcn = lcn.checked_add(off).ok_or("desplazamiento de tramo desbordado")?;
            if lcn < 0 {
                return Err("tramo con posición negativa".into());
            }
            Some(lcn as u64)
        };
        out.push(Run { vcn, lcn: run_lcn, len });
        vcn = vcn.checked_add(len).ok_or("runlist desbordada")?;
    }
    Ok(out)
}

/// Codifica una runlist (para reescribir atributos).
pub fn encode(runs: &[Run]) -> Vec<u8> {
    let signed_bytes =
        |v: i64| (1..=8).find(|n| *n == 8 || (v >> (8 * n - 1) == 0 || v >> (8 * n - 1) == -1)).unwrap_or(8);
    let mut out = Vec::new();
    let mut prev = 0i64;
    for r in runs {
        // La longitud se lee con signo: necesita un byte más si su bit alto queda puesto.
        let ls = signed_bytes(r.len as i64);
        let (os, off) = match r.lcn {
            Some(l) => {
                let off = l as i64 - prev;
                prev = l as i64;
                (signed_bytes(off), off)
            }
            None => (0, 0),
        };
        out.push((os << 4 | ls) as u8);
        out.extend_from_slice(&r.len.to_le_bytes()[..ls]);
        out.extend_from_slice(&off.to_le_bytes()[..os]);
    }
    out.push(0);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_handles_sparse_and_negative_offsets() {
        // 0x21: 1 byte de longitud, 2 de desplazamiento; 0x01: disperso; 0x11 con -0x10.
        let b = [0x21, 0x10, 0x00, 0x01, 0x01, 0x05, 0x11, 0x04, 0xF0, 0x00];
        let r = decode(&b, 0).unwrap();
        assert_eq!(
            r,
            vec![
                Run { vcn: 0, lcn: Some(0x100), len: 0x10 },
                Run { vcn: 0x10, lcn: None, len: 5 },
                Run { vcn: 0x15, lcn: Some(0xF0), len: 4 },
            ]
        );
        assert_eq!(decode(&encode(&r), 0).unwrap(), r);
        assert!(decode(&[0x21, 0x10], 0).is_err());
        // 200 clústeres: en un byte sería negativo; se codifica con dos.
        let r = vec![Run { vcn: 0, lcn: Some(0x4A32), len: 200 }];
        let e = encode(&r);
        assert_eq!(e[0] & 0x0F, 2);
        assert_eq!(decode(&e, 0).unwrap(), r);
        assert!(decode(&[0x11, 0xC8, 0x10, 0x00], 0).is_err());
    }
}
