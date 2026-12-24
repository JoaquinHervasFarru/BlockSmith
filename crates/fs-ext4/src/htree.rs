//! Funciones hash de los índices htree de las carpetas.
//!
//! Variantes (campo `hash_version` de la raíz del índice; las «sin signo» son las
//! mismas con los bytes tratados sin signo, y se usan cuando el superbloque lo indica):
//! 0/3 «legacy», 1/4 «half MD4» (las tres rondas de MD4, RFC 1320, sobre bloques de 32
//! bytes) y 2/5 TEA (el cifrado de Wheeler y Needham, 16 ciclos, sobre bloques de 16
//! bytes). La semilla es la del superbloque o, si es cero, la inicial de MD4. El
//! resultado se valida contra `debugfs dx_hash` en las pruebas.

use crate::superblock::Superblock;

pub const LEGACY: u8 = 0;
pub const HALF_MD4: u8 = 1;
pub const TEA: u8 = 2;
pub const LEGACY_UNSIGNED: u8 = 3;
pub const HALF_MD4_UNSIGNED: u8 = 4;
pub const TEA_UNSIGNED: u8 = 5;

/// Bit de `s_flags`: el volumen usa los hashes sin signo.
const FLAGS_UNSIGNED_HASH: u32 = 0x2;

const DEFAULT_SEED: [u32; 4] = [0x6745_2301, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476];

/// Versión de hash con la que se calcula, a partir de la guardada en la raíz del índice.
pub fn effective_version(stored: u8, sb: &Superblock) -> u8 {
    if stored <= TEA && sb.flags & FLAGS_UNSIGNED_HASH != 0 {
        stored + 3
    } else {
        stored
    }
}

/// Semilla del superbloque como palabras de 32 bits.
pub fn seed_of(sb: &Superblock) -> [u32; 4] {
    sb.hash_seed
}

fn byte(c: u8, signed: bool) -> u32 {
    if signed {
        c as i8 as i32 as u32
    } else {
        c as u32
    }
}

fn legacy(name: &[u8], signed: bool) -> u32 {
    let (mut h0, mut h1) = (0x12a3_fe2du32, 0x37ab_e8f9u32);
    for &c in name {
        let mut h = h1.wrapping_add(h0 ^ byte(c, signed).wrapping_mul(7_152_373));
        if h & 0x8000_0000 != 0 {
            h = h.wrapping_sub(0x7fff_ffff);
        }
        h1 = h0;
        h0 = h;
    }
    h0 << 1
}

/// Convierte hasta `num` palabras del nombre, rellenando con la longitud.
fn str2hashbuf(msg: &[u8], num: usize, signed: bool) -> Vec<u32> {
    let len = msg.len() as u32;
    let mut pad = len | (len << 8);
    pad |= pad << 16;
    let mut out = Vec::with_capacity(num);
    let mut val = pad;
    let n = msg.len().min(num * 4);
    for (i, &c) in msg[..n].iter().enumerate() {
        val = byte(c, signed).wrapping_add(val << 8);
        if i % 4 == 3 {
            out.push(val);
            val = pad;
        }
    }
    if out.len() < num {
        out.push(val);
    }
    while out.len() < num {
        out.push(pad);
    }
    out
}

fn half_md4_transform(buf: &mut [u32; 4], x: &[u32]) {
    let f = |x: u32, y: u32, z: u32| z ^ (x & (y ^ z));
    let g = |x: u32, y: u32, z: u32| (x & y).wrapping_add((x ^ y) & z);
    let h = |x: u32, y: u32, z: u32| x ^ y ^ z;
    let (k2, k3) = (0x5A82_7999u32, 0x6ED9_EBA1u32);
    let [mut a, mut b, mut c, mut d] = *buf;
    macro_rules! r {
        ($f:expr, $a:ident, $b:ident, $c:ident, $d:ident, $x:expr, $s:expr) => {
            $a = $a.wrapping_add($f($b, $c, $d)).wrapping_add($x).rotate_left($s)
        };
    }
    // Ronda 1
    r!(f, a, b, c, d, x[0], 3);
    r!(f, d, a, b, c, x[1], 7);
    r!(f, c, d, a, b, x[2], 11);
    r!(f, b, c, d, a, x[3], 19);
    r!(f, a, b, c, d, x[4], 3);
    r!(f, d, a, b, c, x[5], 7);
    r!(f, c, d, a, b, x[6], 11);
    r!(f, b, c, d, a, x[7], 19);
    // Ronda 2
    r!(g, a, b, c, d, x[1].wrapping_add(k2), 3);
    r!(g, d, a, b, c, x[3].wrapping_add(k2), 5);
    r!(g, c, d, a, b, x[5].wrapping_add(k2), 9);
    r!(g, b, c, d, a, x[7].wrapping_add(k2), 13);
    r!(g, a, b, c, d, x[0].wrapping_add(k2), 3);
    r!(g, d, a, b, c, x[2].wrapping_add(k2), 5);
    r!(g, c, d, a, b, x[4].wrapping_add(k2), 9);
    r!(g, b, c, d, a, x[6].wrapping_add(k2), 13);
    // Ronda 3
    r!(h, a, b, c, d, x[3].wrapping_add(k3), 3);
    r!(h, d, a, b, c, x[7].wrapping_add(k3), 9);
    r!(h, c, d, a, b, x[2].wrapping_add(k3), 11);
    r!(h, b, c, d, a, x[6].wrapping_add(k3), 15);
    r!(h, a, b, c, d, x[1].wrapping_add(k3), 3);
    r!(h, d, a, b, c, x[5].wrapping_add(k3), 9);
    r!(h, c, d, a, b, x[0].wrapping_add(k3), 11);
    r!(h, b, c, d, a, x[4].wrapping_add(k3), 15);
    buf[0] = buf[0].wrapping_add(a);
    buf[1] = buf[1].wrapping_add(b);
    buf[2] = buf[2].wrapping_add(c);
    buf[3] = buf[3].wrapping_add(d);
}

fn tea_transform(buf: &mut [u32; 4], x: &[u32]) {
    const DELTA: u32 = 0x9E37_79B9;
    let (mut sum, mut b0, mut b1) = (0u32, buf[0], buf[1]);
    let (a, b, c, d) = (x[0], x[1], x[2], x[3]);
    for _ in 0..16 {
        sum = sum.wrapping_add(DELTA);
        b0 = b0.wrapping_add(((b1 << 4).wrapping_add(a)) ^ (b1.wrapping_add(sum)) ^ ((b1 >> 5).wrapping_add(b)));
        b1 = b1.wrapping_add(((b0 << 4).wrapping_add(c)) ^ (b0.wrapping_add(sum)) ^ ((b0 >> 5).wrapping_add(d)));
    }
    buf[0] = buf[0].wrapping_add(b0);
    buf[1] = buf[1].wrapping_add(b1);
}

/// Hash de un nombre: (principal, secundario). `None` si la versión no se admite
/// (p. ej. siphash, de las carpetas que distinguen mayúsculas sin cifrar).
pub fn dir_hash(name: &[u8], version: u8, seed: [u32; 4]) -> Option<(u32, u32)> {
    let mut buf = if seed.iter().any(|w| *w != 0) { seed } else { DEFAULT_SEED };
    let (hash, minor) = match version {
        LEGACY | LEGACY_UNSIGNED => (legacy(name, version == LEGACY), 0),
        HALF_MD4 | HALF_MD4_UNSIGNED => {
            let signed = version == HALF_MD4;
            for chunk in name.chunks(32).enumerate().map(|(i, _)| &name[i * 32..]) {
                half_md4_transform(&mut buf, &str2hashbuf(chunk, 8, signed));
            }
            (buf[1], buf[2])
        }
        TEA | TEA_UNSIGNED => {
            let signed = version == TEA;
            for chunk in name.chunks(16).enumerate().map(|(i, _)| &name[i * 16..]) {
                tea_transform(&mut buf, &str2hashbuf(chunk, 4, signed));
            }
            (buf[0], buf[1])
        }
        _ => return None,
    };
    // El bit bajo queda libre (marca de colisión en el índice) y el valor máximo, reservado.
    let mut hash = hash & !1;
    if hash == 0x7fff_ffff << 1 {
        hash = (0x7fff_ffff - 1) << 1;
    }
    Some((hash, minor))
}
