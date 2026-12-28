//! Registros `FILE` de la MFT y la protección contra escrituras partidas («fixups»):
//! los dos últimos bytes de cada tramo de 512 bytes se guardan en la cabecera y en su
//! lugar va un número de secuencia, que debe coincidir en todos los tramos.

use blocksmith_io::endian::{le_u16, le_u32, le_u64};

use crate::attributes::{parse_attributes, Attribute};

pub mod flags {
    pub const IN_USE: u16 = 0x0001;
    pub const DIRECTORY: u16 = 0x0002;
}

/// Números de registro de los archivos del sistema.
pub mod sys {
    pub const MFT: u64 = 0;
    pub const MFTMIRR: u64 = 1;
    pub const LOGFILE: u64 = 2;
    pub const VOLUME: u64 = 3;
    pub const ATTRDEF: u64 = 4;
    pub const ROOT: u64 = 5;
    pub const BITMAP: u64 = 6;
    pub const BOOT: u64 = 7;
    pub const BADCLUS: u64 = 8;
    pub const SECURE: u64 = 9;
    pub const UPCASE: u64 = 10;
    pub const EXTEND: u64 = 11;
    /// Primer registro de archivos de usuario.
    pub const FIRST_USER: u64 = 16;
}

/// Referencia a un registro: número (48 bits) y número de secuencia (16 bits).
pub fn reference(r: u64) -> (u64, u16) {
    (r & 0x0000_FFFF_FFFF_FFFF, (r >> 48) as u16)
}

pub fn make_reference(record: u64, seq: u16) -> u64 {
    record | (seq as u64) << 48
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FixupError {
    BadHeader,
    /// El tramo `n` no termina con el número de secuencia: escritura partida.
    Torn(usize),
}

/// Aplica los fixups de un registro o bloque de índice. `buf` debe tener el tamaño completo.
pub fn apply_fixups(buf: &mut [u8]) -> Result<(), FixupError> {
    let (ofs, count) = (le_u16(buf, 4) as usize, le_u16(buf, 6) as usize);
    if count < 2 || ofs < 8 || ofs + 2 * count > buf.len() || !buf.len().is_multiple_of(count - 1) {
        return Err(FixupError::BadHeader);
    }
    let stride = buf.len() / (count - 1);
    if stride < 256 || !stride.is_power_of_two() {
        return Err(FixupError::BadHeader);
    }
    let usn = [buf[ofs], buf[ofs + 1]];
    for i in 1..count {
        let end = i * stride;
        if buf[end - 2..end] != usn {
            return Err(FixupError::Torn(i - 1));
        }
        let saved = [buf[ofs + 2 * i], buf[ofs + 2 * i + 1]];
        buf[end - 2..end].copy_from_slice(&saved);
    }
    Ok(())
}

/// Prepara un registro para escribirlo: incrementa el número de secuencia y protege cada tramo.
pub fn protect(buf: &mut [u8]) -> Result<(), FixupError> {
    let (ofs, count) = (le_u16(buf, 4) as usize, le_u16(buf, 6) as usize);
    if count < 2 || ofs < 8 || ofs + 2 * count > buf.len() || !buf.len().is_multiple_of(count - 1) {
        return Err(FixupError::BadHeader);
    }
    let stride = buf.len() / (count - 1);
    let mut usn = le_u16(buf, ofs).wrapping_add(1);
    if usn == 0 || usn == 0xFFFF {
        usn = 1;
    }
    buf[ofs..ofs + 2].copy_from_slice(&usn.to_le_bytes());
    for i in 1..count {
        let end = i * stride;
        let (a, b) = (buf[end - 2], buf[end - 1]);
        buf[ofs + 2 * i] = a;
        buf[ofs + 2 * i + 1] = b;
        buf[end - 2..end].copy_from_slice(&usn.to_le_bytes());
    }
    Ok(())
}

/// Registro de la MFT ya corregido.
#[derive(Debug, Clone)]
pub struct FileRecord {
    pub number: u64,
    pub sequence: u16,
    pub links: u16,
    pub flags: u16,
    pub bytes_in_use: u32,
    pub bytes_allocated: u32,
    /// Registro base (0 si este es el registro base).
    pub base: u64,
    pub next_attr_id: u16,
    pub attributes: Vec<Attribute>,
    /// Problemas al leer los atributos.
    pub problems: Vec<String>,
    /// Bytes ya corregidos (sin fixups).
    pub raw: Vec<u8>,
}

impl FileRecord {
    pub fn in_use(&self) -> bool {
        self.flags & flags::IN_USE != 0
    }
    pub fn is_dir(&self) -> bool {
        self.flags & flags::DIRECTORY != 0
    }
    /// Atributos de un tipo (y nombre, vacío = sin nombre).
    pub fn attrs(&self, kind: u32, name: &str) -> impl Iterator<Item = &Attribute> {
        let name = name.to_string();
        self.attributes.iter().filter(move |a| a.kind == kind && a.name == name)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordError {
    /// Registro sin la firma `FILE` (sin usar nunca, o destruido).
    NoSignature,
    /// Firma `BAAD`: el propio NTFS lo marcó como dañado.
    MarkedBad,
    Fixup(FixupError),
    Header(String),
}

/// Interpreta un registro completo (aplica los fixups sobre una copia).
pub fn parse_record(number: u64, raw: &[u8]) -> Result<FileRecord, RecordError> {
    match &raw[..4] {
        b"FILE" => {}
        b"BAAD" => return Err(RecordError::MarkedBad),
        _ => return Err(RecordError::NoSignature),
    }
    let mut b = raw.to_vec();
    apply_fixups(&mut b).map_err(RecordError::Fixup)?;
    let first = le_u16(&b, 0x14) as usize;
    let in_use = le_u32(&b, 0x18);
    let alloc = le_u32(&b, 0x1C);
    if alloc as usize != b.len() || in_use > alloc || first < 0x18 || first >= in_use as usize {
        return Err(RecordError::Header(format!(
            "cabecera imposible (primer atributo {first}, en uso {in_use}, asignado {alloc})"
        )));
    }
    let (attributes, problems) = parse_attributes(&b[..in_use as usize], first);
    Ok(FileRecord {
        number,
        sequence: le_u16(&b, 0x10),
        links: le_u16(&b, 0x12),
        flags: le_u16(&b, 0x16),
        bytes_in_use: in_use,
        bytes_allocated: alloc,
        base: le_u64(&b, 0x20),
        next_attr_id: le_u16(&b, 0x28),
        attributes,
        problems,
        raw: b,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixups_roundtrip_and_detect_torn_writes() {
        let mut b = vec![0u8; 1024];
        b[..4].copy_from_slice(b"FILE");
        b[4..6].copy_from_slice(&0x30u16.to_le_bytes());
        b[6..8].copy_from_slice(&3u16.to_le_bytes());
        b[510] = 0xAB;
        b[1023] = 0xCD;
        let plain = b.clone();
        protect(&mut b).unwrap();
        assert_ne!(b[510], 0xAB);
        let mut c = b.clone();
        apply_fixups(&mut c).unwrap();
        assert_eq!(c[510], 0xAB);
        assert_eq!(c[1023], 0xCD);
        assert!(c[0x36..] == plain[0x36..], "fuera del USA, todo igual");
        let mut torn = b.clone();
        torn[1022] ^= 1;
        assert_eq!(apply_fixups(&mut torn), Err(FixupError::Torn(1)));
    }
}
