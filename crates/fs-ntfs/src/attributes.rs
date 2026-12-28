//! Atributos de un registro de la MFT: cabeceras residentes y no residentes, y los
//! valores que interpretamos ($STANDARD_INFORMATION, $FILE_NAME, $ATTRIBUTE_LIST).

use blocksmith_io::endian::{le_u16, le_u32, le_u64};

use crate::runlist::{decode, Run};

pub mod kind {
    pub const STANDARD_INFORMATION: u32 = 0x10;
    pub const ATTRIBUTE_LIST: u32 = 0x20;
    pub const FILE_NAME: u32 = 0x30;
    pub const OBJECT_ID: u32 = 0x40;
    pub const SECURITY_DESCRIPTOR: u32 = 0x50;
    pub const VOLUME_NAME: u32 = 0x60;
    pub const VOLUME_INFORMATION: u32 = 0x70;
    pub const DATA: u32 = 0x80;
    pub const INDEX_ROOT: u32 = 0x90;
    pub const INDEX_ALLOCATION: u32 = 0xA0;
    pub const BITMAP: u32 = 0xB0;
    pub const REPARSE_POINT: u32 = 0xC0;
    pub const END: u32 = 0xFFFF_FFFF;
}

pub mod attr_flags {
    pub const COMPRESSED: u16 = 0x0001;
    pub const ENCRYPTED: u16 = 0x4000;
    pub const SPARSE: u16 = 0x8000;
}

#[derive(Debug, Clone)]
pub enum Body {
    Resident {
        value: Vec<u8>,
    },
    NonResident {
        start_vcn: u64,
        last_vcn: u64,
        runs: Vec<Run>,
        /// log2 de clústeres por unidad de compresión (0 = sin comprimir).
        compression_unit: u8,
        allocated: u64,
        size: u64,
        initialized: u64,
    },
}

#[derive(Debug, Clone)]
pub struct Attribute {
    pub kind: u32,
    pub name: String,
    pub flags: u16,
    pub id: u16,
    /// Offset y longitud de la cabecera del atributo dentro del registro.
    pub offset: usize,
    pub length: usize,
    pub body: Body,
}

impl Attribute {
    pub fn is_resident(&self) -> bool {
        matches!(self.body, Body::Resident { .. })
    }
    pub fn value(&self) -> Option<&[u8]> {
        match &self.body {
            Body::Resident { value } => Some(value),
            _ => None,
        }
    }
    /// Tamaño lógico del valor.
    pub fn size(&self) -> u64 {
        match &self.body {
            Body::Resident { value } => value.len() as u64,
            Body::NonResident { size, .. } => *size,
        }
    }
}

/// Unidades UTF-16 little endian de un búfer.
pub fn u16s(b: &[u8]) -> Vec<u16> {
    b.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect()
}

pub fn utf16(b: &[u8]) -> String {
    String::from_utf16_lossy(&u16s(b))
}

/// Lee los atributos de un registro corregido hasta el marcador final.
pub fn parse_attributes(b: &[u8], first: usize) -> (Vec<Attribute>, Vec<String>) {
    let (mut out, mut problems) = (Vec::new(), Vec::new());
    let mut p = first;
    loop {
        if p + 4 > b.len() {
            problems.push("los atributos terminan sin el marcador final".into());
            break;
        }
        let kind = le_u32(b, p);
        if kind == kind::END {
            break;
        }
        let len = le_u32(b, p + 4) as usize;
        if len < 0x18 || len % 8 != 0 || p + len > b.len() {
            problems.push(format!("atributo {kind:#x} con longitud imposible ({len}) en el byte {p}"));
            break;
        }
        let a = &b[p..p + len];
        let (name_len, name_ofs) = (a[9] as usize, le_u16(a, 0x0A) as usize);
        if name_ofs + 2 * name_len > len {
            problems.push(format!("atributo {kind:#x}: nombre fuera del atributo"));
            p += len;
            continue;
        }
        let name = utf16(&a[name_ofs..name_ofs + 2 * name_len]);
        let flags = le_u16(a, 0x0C);
        let id = le_u16(a, 0x0E);
        let body = if a[8] == 0 {
            let (vlen, vofs) = (le_u32(a, 0x10) as usize, le_u16(a, 0x14) as usize);
            if vofs + vlen > len {
                problems.push(format!("atributo {kind:#x}: valor residente fuera del atributo"));
                p += len;
                continue;
            }
            Body::Resident { value: a[vofs..vofs + vlen].to_vec() }
        } else {
            if len < 0x40 {
                problems.push(format!("atributo no residente {kind:#x} demasiado corto"));
                p += len;
                continue;
            }
            let start_vcn = le_u64(a, 0x10);
            let mp = le_u16(a, 0x20) as usize;
            if mp >= len {
                problems.push(format!("atributo {kind:#x}: runlist fuera del atributo"));
                p += len;
                continue;
            }
            match decode(&a[mp..], start_vcn) {
                Ok(runs) => Body::NonResident {
                    start_vcn,
                    last_vcn: le_u64(a, 0x18),
                    runs,
                    compression_unit: a[0x22],
                    allocated: le_u64(a, 0x28),
                    size: le_u64(a, 0x30),
                    initialized: le_u64(a, 0x38),
                },
                Err(e) => {
                    problems.push(format!("atributo {kind:#x}: runlist no válida ({e})"));
                    p += len;
                    continue;
                }
            }
        };
        out.push(Attribute { kind, name, flags, id, offset: p, length: len, body });
        p += len;
    }
    (out, problems)
}

pub mod namespace {
    pub const POSIX: u8 = 0;
    pub const WIN32: u8 = 1;
    pub const DOS: u8 = 2;
    pub const WIN32_AND_DOS: u8 = 3;
}

/// Bit de directorio en los atributos de archivo de $FILE_NAME.
pub const FILE_ATTR_DIRECTORY: u32 = 0x1000_0000;
pub const FILE_ATTR_REPARSE: u32 = 0x0000_0400;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileName {
    pub parent: u64,
    pub allocated: u64,
    pub size: u64,
    pub attributes: u32,
    pub namespace: u8,
    pub name: String,
    /// Nombre en UTF-16 tal cual (para comparar con la tabla de mayúsculas).
    pub units: Vec<u16>,
}

impl FileName {
    pub fn parse(v: &[u8]) -> Option<Self> {
        if v.len() < 0x42 {
            return None;
        }
        let n = v[0x40] as usize;
        if v.len() < 0x42 + 2 * n {
            return None;
        }
        let units = u16s(&v[0x42..0x42 + 2 * n]);
        Some(Self {
            parent: le_u64(v, 0),
            allocated: le_u64(v, 0x28),
            size: le_u64(v, 0x30),
            attributes: le_u32(v, 0x38),
            namespace: v[0x41],
            name: String::from_utf16_lossy(&units),
            units,
        })
    }
    pub fn is_dir(&self) -> bool {
        self.attributes & FILE_ATTR_DIRECTORY != 0
    }
}

/// Entrada de $ATTRIBUTE_LIST: dónde está cada atributo (o fragmento) del archivo.
#[derive(Debug, Clone)]
pub struct ListEntry {
    pub kind: u32,
    pub name: String,
    pub start_vcn: u64,
    pub record: u64,
    pub id: u16,
}

pub fn parse_attribute_list(v: &[u8]) -> Vec<ListEntry> {
    let mut out = Vec::new();
    let mut p = 0;
    while p + 0x1A <= v.len() {
        let len = le_u16(v, p + 4) as usize;
        if len < 0x1A || p + len > v.len() {
            break;
        }
        let (nl, no) = (v[p + 6] as usize, v[p + 7] as usize);
        let name = if no + 2 * nl <= len { utf16(&v[p + no..p + no + 2 * nl]) } else { String::new() };
        out.push(ListEntry {
            kind: le_u32(v, p),
            name,
            start_vcn: le_u64(v, p + 8),
            record: le_u64(v, p + 0x10),
            id: le_u16(v, p + 0x18),
        });
        p += len;
    }
    out
}
