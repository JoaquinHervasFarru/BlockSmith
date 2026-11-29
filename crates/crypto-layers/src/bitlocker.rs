//! BitLocker y BitLocker To Go (Windows 7 y posteriores), según la documentación
//! pública del formato («BitLocker Drive Encryption (BDE) format»).
//!
//! - El sector de arranque del volumen lleva la firma `-FVE-FS-` (o `MSWIN4.1` en To Go)
//!   y los offsets de las **tres copias** de los metadatos FVE.
//! - Cada copia contiene entradas: las claves maestras del volumen (VMK), una por
//!   protector (contraseña, clave de recuperación, archivo de inicio .BEK, TPM o clave
//!   en claro si el cifrado está suspendido), y la clave de cifrado del volumen (FVEK)
//!   protegida con la VMK. Las claves se protegen con AES-CCM.
//! - Los primeros sectores del volumen original se guardan reubicados y cifrados en otro
//!   sitio; las zonas de metadatos se leen como ceros.
//!
//! Se admiten AES-XTS (Windows 10 y posteriores) y AES-CBC sin difusor. El difusor
//! «Elephant» (volúmenes creados con Windows 7 o anteriores) se detecta y se informa.

use std::sync::Arc;

use blocksmith_io::endian::{le_u16, le_u32, le_u64};
use blocksmith_io::BlockDevice;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::cipher::SectorCipher;
use crate::device::{Extent, UnlockedLayer};
use crate::{aesccm, CryptoError, EncryptionInfo, HeaderCopy, ProtectorKind, SchemeKind, Secret};

pub const VOLUME_SIGNATURE: &[u8; 8] = b"-FVE-FS-";
const TOGO_SIGNATURE: &[u8; 8] = b"MSWIN4.1";
/// GUID {4967d63b-2e29-4ad8-8399-f6a339e3d001} tal como se guarda en disco.
const BITLOCKER_GUID: [u8; 16] =
    [0x3b, 0xd6, 0x67, 0x49, 0x29, 0x2e, 0xd8, 0x4a, 0x83, 0x99, 0xf6, 0xa3, 0x39, 0xe3, 0xd0, 0x01];
const GUID_OFFSET: usize = 160;
const GUID_OFFSET_TOGO: usize = 424;
/// Tamaño de cada zona de metadatos FVE.
pub const METADATA_AREA: u64 = 64 * 1024;
const BLOCK_HEADER: usize = 64;
const METADATA_HEADER: usize = 48;
const ENTRY_HEADER: usize = 8;
const VMK_HEADER: usize = 28;
/// Iteraciones del estiramiento de claves derivadas de contraseñas.
const STRETCH_ROUNDS: u64 = 0x10_0000;

pub mod entry {
    pub const PROPERTY: u16 = 0x0000;
    pub const VMK: u16 = 0x0002;
    pub const FVEK: u16 = 0x0003;
    pub const STARTUP_KEY: u16 = 0x0006;
    pub const DESCRIPTION: u16 = 0x0007;
    pub const VOLUME_HEADER: u16 = 0x000f;
}

pub mod value {
    pub const KEY: u16 = 0x0001;
    pub const UNICODE: u16 = 0x0002;
    pub const STRETCH_KEY: u16 = 0x0003;
    pub const ENCRYPTED_KEY: u16 = 0x0005;
    pub const VMK: u16 = 0x0008;
    pub const EXTERNAL_KEY: u16 = 0x0009;
    pub const OFFSET_SIZE: u16 = 0x000f;
}

pub mod protection {
    pub const CLEAR_KEY: u16 = 0x0000;
    pub const TPM: u16 = 0x0100;
    pub const STARTUP_KEY: u16 = 0x0200;
    pub const TPM_PIN: u16 = 0x0500;
    pub const RECOVERY_PASSWORD: u16 = 0x0800;
    pub const PASSWORD: u16 = 0x2000;
}

/// Métodos de cifrado del volumen.
pub mod method {
    pub const AES128_CBC_DIFFUSER: u16 = 0x8000;
    pub const AES256_CBC_DIFFUSER: u16 = 0x8001;
    pub const AES128_CBC: u16 = 0x8002;
    pub const AES256_CBC: u16 = 0x8003;
    pub const AES128_XTS: u16 = 0x8004;
    pub const AES256_XTS: u16 = 0x8005;
}

fn method_name(m: u16) -> &'static str {
    match m {
        method::AES128_CBC_DIFFUSER => "AES-CBC 128 con difusor",
        method::AES256_CBC_DIFFUSER => "AES-CBC 256 con difusor",
        method::AES128_CBC => "AES-CBC 128",
        method::AES256_CBC => "AES-CBC 256",
        method::AES128_XTS => "AES-XTS 128",
        method::AES256_XTS => "AES-XTS 256",
        _ => "desconocido",
    }
}

/// Valida el formato de una clave de recuperación de 48 dígitos
/// (8 grupos de 6). Cada grupo debe ser múltiplo de 11 y menor que 720 896.
/// Se usa en la UI para avisar de errores de tecleo antes de intentar desbloquear.
pub fn validate_recovery_password(input: &str) -> Result<[u16; 8], usize> {
    let groups: Vec<&str> = input.trim().split('-').map(str::trim).collect();
    if groups.len() != 8 {
        return Err(groups.len().min(8));
    }
    let mut out = [0u16; 8];
    for (i, g) in groups.iter().enumerate() {
        let ok = g.len() == 6 && g.bytes().all(|b| b.is_ascii_digit());
        let n: u32 = if ok { g.parse().map_err(|_| i)? } else { return Err(i) };
        if !n.is_multiple_of(11) || n >= 720_896 {
            return Err(i);
        }
        out[i] = (n / 11) as u16;
    }
    Ok(out)
}

/// Entrada de metadatos: tipo, tipo de valor y datos (sin la cabecera de 8 bytes).
#[derive(Debug, Clone)]
pub struct Entry {
    pub etype: u16,
    pub value: u16,
    pub data: Vec<u8>,
}

fn parse_entries(mut b: &[u8]) -> Result<Vec<Entry>, String> {
    let mut out = Vec::new();
    while b.len() >= ENTRY_HEADER {
        let size = le_u16(b, 0) as usize;
        if size == 0 {
            break;
        }
        if size < ENTRY_HEADER || size > b.len() {
            return Err(format!("entrada de {size} bytes con {} disponibles", b.len()));
        }
        out.push(Entry { etype: le_u16(b, 2), value: le_u16(b, 4), data: b[ENTRY_HEADER..size].to_vec() });
        b = &b[size..];
    }
    Ok(out)
}

/// Clave protegida con AES-CCM: nonce (fecha + contador), etiqueta y datos cifrados.
fn ccm_open(key: &[u8], data: &[u8]) -> Result<Zeroizing<Vec<u8>>, CryptoError> {
    if data.len() < 12 + 16 {
        return Err(CryptoError::BadHeader("clave cifrada demasiado corta".into()));
    }
    let nonce: [u8; 12] = data[..12].try_into().expect("12 bytes");
    aesccm::decrypt(key, &nonce, &data[12..28], &data[28..])
}

/// Clave contenida en un bloque descifrado: entrada de valor KEY con método (u32) y clave.
fn key_payload(plain: &[u8]) -> Result<(u16, Zeroizing<Vec<u8>>), CryptoError> {
    let size = if plain.len() >= 2 { le_u16(plain, 0) as usize } else { 0 };
    if plain.len() < 12 || size < 12 || size > plain.len() || le_u16(plain, 4) != value::KEY {
        return Err(CryptoError::BadHeader("la clave descifrada no tiene el formato esperado".into()));
    }
    Ok((le_u16(plain, 8), Zeroizing::new(plain[12..size].to_vec())))
}

/// Clave de 256 bits derivada de una contraseña o una clave de recuperación:
/// SHA-256 encadenado un millón de veces con la sal del protector.
fn stretch(initial: &[u8; 32], salt: &[u8]) -> Zeroizing<[u8; 32]> {
    let mut buf = Zeroizing::new([0u8; 88]);
    buf[32..64].copy_from_slice(initial);
    buf[64..80].copy_from_slice(&salt[..16]);
    for count in 0..STRETCH_ROUNDS {
        buf[80..88].copy_from_slice(&count.to_le_bytes());
        let h = Sha256::digest(&buf[..]);
        buf[..32].copy_from_slice(&h);
    }
    let mut out = Zeroizing::new([0u8; 32]);
    out.copy_from_slice(&buf[..32]);
    out
}

fn recovery_initial(groups: &[u16; 8]) -> [u8; 32] {
    let mut raw = Zeroizing::new([0u8; 16]);
    for (i, g) in groups.iter().enumerate() {
        raw[2 * i..2 * i + 2].copy_from_slice(&g.to_le_bytes());
    }
    Sha256::digest(&raw[..]).into()
}

fn password_initial(password: &str) -> [u8; 32] {
    let utf16: Zeroizing<Vec<u8>> = Zeroizing::new(password.encode_utf16().flat_map(u16::to_le_bytes).collect());
    Sha256::digest(Sha256::digest(&utf16[..])).into()
}

/// Protector de una VMK.
#[derive(Debug, Clone)]
pub struct Vmk {
    pub guid: [u8; 16],
    pub protection: u16,
    pub description: Option<String>,
    nested: Vec<Entry>,
}

impl Vmk {
    fn salt(&self) -> Option<&[u8]> {
        self.nested.iter().find(|e| e.value == value::STRETCH_KEY && e.data.len() >= 20).map(|e| &e.data[4..20])
    }
    fn encrypted(&self) -> Option<&[u8]> {
        self.nested.iter().find(|e| e.value == value::ENCRYPTED_KEY).map(|e| e.data.as_slice())
    }
    fn clear_key(&self) -> Option<&[u8]> {
        self.nested.iter().find(|e| e.value == value::KEY && e.data.len() > 4).map(|e| &e.data[4..])
    }
}

/// Metadatos FVE de una copia válida.
#[derive(Debug, Clone)]
pub struct Metadata {
    pub encrypted_size: u64,
    pub volume_header_offset: u64,
    pub volume_header_size: u64,
    pub method: u16,
    pub volume_guid: [u8; 16],
    pub description: Option<String>,
    pub vmks: Vec<Vmk>,
    fvek: Option<Vec<u8>>,
    /// Bytes de la copia (cabecera de bloque, cabecera de metadatos y entradas).
    raw: Vec<u8>,
}

fn utf16(data: &[u8]) -> String {
    let units: Vec<u16> =
        data.as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).take_while(|u| *u != 0).collect();
    String::from_utf16_lossy(&units)
}

fn parse_metadata(dev: &dyn BlockDevice, offset: u64) -> Result<Metadata, String> {
    if offset + METADATA_AREA > dev.len() {
        return Err("fuera del dispositivo".into());
    }
    let b = dev.read_vec(offset, METADATA_AREA as usize).map_err(|e| e.to_string())?;
    if &b[..8] != VOLUME_SIGNATURE {
        return Err("no hay firma -FVE-FS-".into());
    }
    match le_u16(&b, 10) {
        2 => {}
        1 => return Err("formato de Windows Vista (no soportado)".into()),
        v => return Err(format!("versión {v} desconocida")),
    }
    let h = BLOCK_HEADER;
    let size = le_u32(&b, h) as usize;
    if le_u32(&b, h + 4) != 1 || le_u32(&b, h + 8) as usize != METADATA_HEADER || le_u32(&b, h + 12) as usize != size {
        return Err("cabecera de metadatos no válida".into());
    }
    if !(METADATA_HEADER..=b.len() - BLOCK_HEADER).contains(&size) {
        return Err(format!("tamaño de metadatos imposible ({size})"));
    }
    let entries = parse_entries(&b[h + METADATA_HEADER..h + size])?;
    let mut m = Metadata {
        encrypted_size: le_u64(&b, 16),
        volume_header_offset: le_u64(&b, 56),
        volume_header_size: le_u32(&b, 28) as u64 * 512,
        method: le_u16(&b, h + 36),
        volume_guid: b[h + 16..h + 32].try_into().expect("16 bytes"),
        description: None,
        vmks: vec![],
        fvek: None,
        raw: b[..h + size].to_vec(),
    };
    for e in entries {
        match (e.etype, e.value) {
            (entry::VMK, value::VMK) if e.data.len() >= VMK_HEADER => {
                let nested = parse_entries(&e.data[VMK_HEADER..])?;
                let description = nested.iter().find(|n| n.value == value::UNICODE).map(|n| utf16(&n.data));
                m.vmks.push(Vmk {
                    guid: e.data[..16].try_into().expect("16 bytes"),
                    protection: le_u16(&e.data, 26),
                    description,
                    nested,
                });
            }
            (entry::FVEK, value::ENCRYPTED_KEY) => m.fvek = Some(e.data),
            (entry::VOLUME_HEADER, value::OFFSET_SIZE) if e.data.len() >= 16 => {
                m.volume_header_offset = le_u64(&e.data, 0);
                m.volume_header_size = le_u64(&e.data, 8);
            }
            (entry::DESCRIPTION, value::UNICODE) => m.description = Some(utf16(&e.data)),
            _ => {}
        }
    }
    if m.fvek.is_none() {
        return Err("falta la clave de cifrado del volumen (FVEK)".into());
    }
    Ok(m)
}

/// Cabecera BitLocker leída: sector de arranque y metadatos.
#[derive(Debug, Clone)]
pub struct Header {
    pub togo: bool,
    pub sector_size: u32,
    pub metadata_offsets: [u64; 3],
    pub copies: Vec<HeaderCopy>,
    pub meta: Metadata,
    /// Tamaño del dispositivo cifrado (la partición).
    pub volume_len: u64,
}

/// Busca BitLocker al principio del dispositivo. `Ok(None)` si no lo hay.
pub fn probe(dev: &dyn BlockDevice) -> Result<Option<Header>, CryptoError> {
    if dev.len() < 4 * METADATA_AREA {
        return Ok(None);
    }
    let boot = dev.read_vec(0, 512)?;
    let togo = &boot[3..11] == TOGO_SIGNATURE;
    if &boot[3..11] != VOLUME_SIGNATURE && !togo {
        return Ok(None);
    }
    let g = if togo { GUID_OFFSET_TOGO } else { GUID_OFFSET };
    if boot[g..g + 16] != BITLOCKER_GUID {
        return Ok(None);
    }
    let offsets = [le_u64(&boot, g + 16), le_u64(&boot, g + 24), le_u64(&boot, g + 32)];
    let sector_size = le_u16(&boot, 11) as u32;
    if !(512..=4096).contains(&sector_size) || !sector_size.is_power_of_two() {
        return Err(CryptoError::BadHeader(format!("tamaño de sector no válido ({sector_size})")));
    }
    let parsed: Vec<Result<Metadata, String>> = offsets.iter().map(|o| parse_metadata(dev, *o)).collect();
    let good = parsed.iter().position(|p| p.is_ok()).ok_or_else(|| {
        CryptoError::BadHeader(format!(
            "ninguna de las tres copias de los metadatos de BitLocker es válida ({})",
            parsed.iter().filter_map(|p| p.as_ref().err().cloned()).collect::<Vec<_>>().join("; ")
        ))
    })?;
    let meta = parsed[good].clone().expect("válida");
    let copies = offsets
        .iter()
        .zip(&parsed)
        .enumerate()
        .map(|(i, (o, p))| {
            let (ok, detail) = match p {
                Ok(m) if m.raw == meta.raw => (true, None),
                Ok(_) => (false, Some("distinta de la copia en uso".to_string())),
                Err(e) => (false, Some(e.clone())),
            };
            HeaderCopy { label: format!("Metadatos FVE, copia {}", i + 1), offset: *o, ok, detail }
        })
        .collect();
    Ok(Some(Header { togo, sector_size, metadata_offsets: offsets, copies, meta, volume_len: dev.len() }))
}

impl Header {
    pub fn info(&self) -> EncryptionInfo {
        let mut protectors = Vec::new();
        for v in &self.meta.vmks {
            let p = match v.protection {
                protection::PASSWORD => ProtectorKind::Password,
                protection::RECOVERY_PASSWORD => ProtectorKind::Recovery,
                protection::STARTUP_KEY => ProtectorKind::Keyfile,
                protection::CLEAR_KEY => ProtectorKind::ClearKey,
                _ => ProtectorKind::Tpm,
            };
            if !protectors.contains(&p) {
                protectors.push(p);
            }
        }
        let mut cipher = method_name(self.meta.method).to_string();
        cipher.push_str(&format!(", sectores de {} B", self.sector_size));
        if self.meta.encrypted_size < self.volume_len {
            cipher.push_str(", cifrado a medias");
        }
        EncryptionInfo {
            scheme: SchemeKind::Bitlocker,
            cipher,
            header_ok: self.copies[0].ok,
            backup_headers_ok: self.copies[1..].iter().all(|c| c.ok),
            protectors,
            uuid: Some(guid_string(&self.meta.volume_guid)),
            label: self.meta.description.clone(),
            keyslots: self.meta.vmks.len() as u32,
            data_offset: 0,
            copies: self.copies.clone(),
        }
    }

    /// VMK a partir del secreto: clave de recuperación de 48 dígitos, archivo .BEK o
    /// contraseña. Si el cifrado está suspendido (clave en claro), no hace falta.
    fn vmk(&self, secret: &Secret) -> Result<Zeroizing<Vec<u8>>, CryptoError> {
        let open = |v: &Vmk, key: &[u8]| -> Result<Zeroizing<Vec<u8>>, CryptoError> {
            let enc = v.encrypted().ok_or_else(|| CryptoError::BadHeader("protector sin clave cifrada".into()))?;
            Ok(key_payload(&ccm_open(key, enc)?)?.1)
        };
        for v in self.meta.vmks.iter().filter(|v| v.protection == protection::CLEAR_KEY) {
            if let Some(k) = v.clear_key() {
                return open(v, k);
            }
        }
        let text = std::str::from_utf8(secret.expose()).ok();
        if let Some(groups) = text.and_then(|t| validate_recovery_password(t).ok()) {
            let initial = recovery_initial(&groups);
            for v in self.meta.vmks.iter().filter(|v| v.protection == protection::RECOVERY_PASSWORD) {
                if let Some(salt) = v.salt() {
                    if let Ok(k) = open(v, &stretch(&initial, salt)[..]) {
                        return Ok(k);
                    }
                }
            }
            return Err(CryptoError::WrongSecret);
        }
        if let Some((guid, key)) = parse_bek(secret.expose()) {
            for v in self.meta.vmks.iter().filter(|v| v.protection == protection::STARTUP_KEY) {
                if v.guid == guid {
                    return open(v, &key);
                }
            }
            return Err(CryptoError::BadHeader("el archivo de clave no corresponde a este volumen".into()));
        }
        if let Some(pw) = text {
            let initial = password_initial(pw);
            for v in self.meta.vmks.iter().filter(|v| v.protection == protection::PASSWORD) {
                if let Some(salt) = v.salt() {
                    if let Ok(k) = open(v, &stretch(&initial, salt)[..]) {
                        return Ok(k);
                    }
                }
            }
        }
        if self.meta.vmks.iter().all(|v| matches!(v.protection, protection::TPM | protection::TPM_PIN)) {
            return Err(CryptoError::BadHeader(
                "el volumen solo se protege con el TPM del equipo: usa la clave de recuperación de 48 dígitos".into(),
            ));
        }
        Err(CryptoError::WrongSecret)
    }

    pub fn unlock(&self, dev: &dyn BlockDevice, secret: &Secret) -> Result<UnlockedLayer, CryptoError> {
        let vmk = self.vmk(secret)?;
        let fvek_enc = self.meta.fvek.as_deref().expect("comprobada al leer");
        let (m, fvek) = key_payload(&ccm_open(&vmk, fvek_enc)?)?;
        let m = if m == 0 { self.meta.method } else { m };
        let ss = self.sector_size as usize;
        let (spec, key_len) = match m {
            method::AES128_XTS => ("aes-xts-plain64", 32),
            method::AES256_XTS => ("aes-xts-plain64", 64),
            method::AES128_CBC => ("aes-cbc-eboiv", 16),
            method::AES256_CBC => ("aes-cbc-eboiv", 32),
            method::AES128_CBC_DIFFUSER | method::AES256_CBC_DIFFUSER => {
                return Err(CryptoError::Unsupported(
                    "BitLocker con difusor Elephant (volúmenes cifrados con Windows 7 o anteriores)",
                ))
            }
            _ => return Err(CryptoError::Unsupported("método de cifrado de BitLocker desconocido")),
        };
        if fvek.len() < key_len {
            return Err(CryptoError::BadHeader("la clave del volumen es demasiado corta".into()));
        }
        // El tweak de XTS es el número de sector (en sectores del volumen); el IV de CBC
        // se calcula a partir del offset en bytes.
        let cipher = SectorCipher::new(spec, &fvek[..key_len], ss, true, 0)?;
        let map = self.map(dev.len())?;
        Ok(UnlockedLayer {
            scheme: SchemeKind::Bitlocker,
            data_offset: 0,
            data_len: dev.len() - dev.len() % ss as u64,
            cipher: Arc::new(cipher),
            map: Arc::new(map),
        })
    }

    /// Mapa de la vista descifrada.
    fn map(&self, len: u64) -> Result<Vec<Extent>, CryptoError> {
        let ss = self.sector_size as u64;
        let len = len - len % ss;
        let vh_off = self.meta.volume_header_offset;
        let vh_len = self.meta.volume_header_size;
        let encrypted = self.meta.encrypted_size.min(len);
        if vh_len == 0 || !vh_len.is_multiple_of(ss) || !vh_off.is_multiple_of(ss) || vh_off + vh_len > len {
            return Err(CryptoError::BadHeader("ubicación de los primeros sectores reubicados no válida".into()));
        }
        // Zonas que se leen como ceros: metadatos y la copia reubicada de los primeros sectores.
        let mut zero: Vec<(u64, u64)> = self.metadata_offsets.iter().map(|o| (*o, METADATA_AREA)).collect();
        zero.push((vh_off, vh_len));
        zero.sort();
        let mut map = vec![Extent::Crypt { logical: 0, len: vh_len, physical: vh_off, iv_base: vh_off / ss }];
        let mut pos = vh_len;
        let push_normal = |map: &mut Vec<Extent>, from: u64, to: u64| {
            // Tramos normales: cifrados hasta `encrypted`, en claro después.
            let mid = encrypted.clamp(from, to);
            if from < mid {
                map.push(Extent::Crypt { logical: from, len: mid - from, physical: from, iv_base: from / ss });
            }
            if mid < to {
                map.push(Extent::Plain { logical: mid, len: to - mid, physical: mid });
            }
        };
        for (start, size) in zero {
            let (start, end) = (start.max(pos), (start + size).min(len));
            if start >= end {
                continue;
            }
            push_normal(&mut map, pos, start);
            map.push(Extent::Zero { logical: start, len: end - start });
            pos = end;
        }
        push_normal(&mut map, pos, len);
        Ok(map)
    }

    /// Escrituras que restauran las copias dañadas de los metadatos a partir de la buena.
    pub fn repair_writes(&self) -> Option<Vec<(u64, Vec<u8>)>> {
        let bad: Vec<u64> = self.copies.iter().filter(|c| !c.ok).map(|c| c.offset).collect();
        if bad.is_empty() {
            return None;
        }
        let mut bytes = self.meta.raw.clone();
        bytes.resize(bytes.len().div_ceil(512) * 512, 0);
        Some(bad.into_iter().filter(|o| o + METADATA_AREA <= self.volume_len).map(|o| (o, bytes.clone())).collect())
    }
}

fn guid_string(g: &[u8; 16]) -> String {
    format!(
        "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{}",
        le_u32(g, 0),
        le_u16(g, 4),
        le_u16(g, 6),
        g[8],
        g[9],
        g[10..].iter().map(|b| format!("{b:02x}")).collect::<String>()
    )
}

/// Archivo de clave de inicio (.BEK): GUID del protector y clave de 256 bits.
fn parse_bek(b: &[u8]) -> Option<([u8; 16], Zeroizing<Vec<u8>>)> {
    if b.len() < METADATA_HEADER + ENTRY_HEADER || le_u32(b, 4) != 1 || le_u32(b, 8) as usize != METADATA_HEADER {
        return None;
    }
    let size = (le_u32(b, 0) as usize).min(b.len());
    let entries = parse_entries(b.get(METADATA_HEADER..size)?).ok()?;
    let e = entries.iter().find(|e| e.etype == entry::STARTUP_KEY && e.value == value::EXTERNAL_KEY)?;
    let guid: [u8; 16] = e.data.get(..16)?.try_into().ok()?;
    let nested = parse_entries(e.data.get(24..)?).ok()?;
    let key = nested.iter().find(|n| n.value == value::KEY && n.data.len() >= 4 + 32)?;
    Some((guid, Zeroizing::new(key.data[4..4 + 32].to_vec())))
}

/// Generador de volúmenes BitLocker para pruebas (no lo usa la aplicación).
pub mod fixtures {
    use super::*;

    pub struct Options<'a> {
        pub method: u16,
        pub sector_size: u32,
        pub recovery_password: Option<&'a str>,
        pub password: Option<&'a str>,
        /// Crea un protector de archivo de inicio y devuelve su .BEK.
        pub startup_key: bool,
        /// Cifrado suspendido: la VMK se guarda con una clave en claro.
        pub clear_key: bool,
        /// Bytes cifrados desde el principio (el resto queda en claro). `None` = todo.
        pub encrypted_size: Option<u64>,
    }

    impl Default for Options<'_> {
        fn default() -> Self {
            Self {
                method: method::AES128_XTS,
                sector_size: 512,
                recovery_password: None,
                password: None,
                startup_key: false,
                clear_key: false,
                encrypted_size: None,
            }
        }
    }

    pub struct Built {
        pub image: Vec<u8>,
        /// Contenido que se ve al descifrar (con ceros en las zonas reservadas).
        pub expected_plain: Vec<u8>,
        pub fvek: Vec<u8>,
        pub bek: Option<Vec<u8>>,
        pub metadata_offsets: [u64; 3],
    }

    fn entry(etype: u16, val: u16, data: &[u8]) -> Vec<u8> {
        let mut e = Vec::with_capacity(ENTRY_HEADER + data.len());
        e.extend(((ENTRY_HEADER + data.len()) as u16).to_le_bytes());
        e.extend(etype.to_le_bytes());
        e.extend(val.to_le_bytes());
        e.extend(1u16.to_le_bytes());
        e.extend_from_slice(data);
        e
    }

    fn key_entry(m: u32, key: &[u8]) -> Vec<u8> {
        let mut d = m.to_le_bytes().to_vec();
        d.extend_from_slice(key);
        entry(entry::PROPERTY, value::KEY, &d)
    }

    /// Bloque AES-CCM con la clave `inner` (como entrada KEY) protegida con `key`.
    fn sealed(key: &[u8], nonce_counter: &mut u32, m: u32, inner: &[u8]) -> Vec<u8> {
        let mut nonce = [0u8; 12];
        nonce[..8].copy_from_slice(&0x01D9_0000_0000_0000u64.to_le_bytes());
        nonce[8..].copy_from_slice(&nonce_counter.to_le_bytes());
        *nonce_counter += 1;
        let (tag, ct) = aesccm::encrypt(key, &nonce, &key_entry(m, inner)).expect("clave AES válida");
        let mut d = nonce.to_vec();
        d.extend(tag);
        d.extend(ct);
        entry(entry::PROPERTY, value::ENCRYPTED_KEY, &d)
    }

    fn vmk_entry(guid: [u8; 16], prot: u16, nested: &[Vec<u8>]) -> Vec<u8> {
        let mut d = guid.to_vec();
        d.extend(0x01D9_0000_0000_0000u64.to_le_bytes());
        d.extend(0u16.to_le_bytes());
        d.extend(prot.to_le_bytes());
        nested.iter().for_each(|n| d.extend(n));
        entry(entry::VMK, value::VMK, &d)
    }

    fn stretch_entry(salt: &[u8; 16]) -> Vec<u8> {
        let mut d = 0x1000u32.to_le_bytes().to_vec();
        d.extend_from_slice(salt);
        entry(entry::PROPERTY, value::STRETCH_KEY, &d)
    }

    fn unicode(text: &str) -> Vec<u8> {
        text.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect()
    }

    /// Crea un volumen BitLocker a partir de `plain` (el volumen en claro, p. ej. NTFS).
    pub fn build(plain: &[u8], o: &Options) -> Built {
        let ss = o.sector_size as u64;
        let len = plain.len() as u64;
        assert!(len.is_multiple_of(ss) && len >= 64 * METADATA_AREA, "volumen demasiado pequeño");
        let seed = |i: u8| -> Vec<u8> { (0..64).map(|j| (j as u8).wrapping_mul(31).wrapping_add(i * 7 + 1)).collect() };
        let key_len = match o.method {
            method::AES128_XTS => 32,
            method::AES256_XTS => 64,
            method::AES128_CBC => 16,
            method::AES256_CBC => 32,
            _ => panic!("método no soportado por el generador"),
        };
        let fvek = seed(1)[..key_len].to_vec();
        let vmk = seed(2)[..32].to_vec();
        let volume_guid: [u8; 16] = std::array::from_fn(|i| 0x40 + i as u8);
        // Zonas de metadatos repartidas por el volumen y primeros sectores reubicados.
        let unit = len / 4 / METADATA_AREA * METADATA_AREA;
        let offsets = [unit, 2 * unit, 3 * unit];
        let vh_off = unit + METADATA_AREA;
        let vh_len = 16 * ss.max(512);
        let mut counter = 1u32;
        let mut entries: Vec<Vec<u8>> = Vec::new();
        let mut bek = None;
        if o.clear_key {
            let clear = seed(3)[..32].to_vec();
            entries.push(vmk_entry(
                [0x11; 16],
                protection::CLEAR_KEY,
                &[key_entry(0x2000, &clear), sealed(&clear, &mut counter, 0x2000, &vmk)],
            ));
        }
        if let Some(rp) = o.recovery_password {
            let salt: [u8; 16] = std::array::from_fn(|i| 0xA0 + i as u8);
            let key = stretch(&recovery_initial(&validate_recovery_password(rp).expect("clave válida")), &salt);
            entries.push(vmk_entry(
                [0x22; 16],
                protection::RECOVERY_PASSWORD,
                &[
                    entry(entry::PROPERTY, value::UNICODE, &unicode("Clave de recuperación")),
                    stretch_entry(&salt),
                    sealed(&key[..], &mut counter, 0x2000, &vmk),
                ],
            ));
        }
        if let Some(pw) = o.password {
            let salt: [u8; 16] = std::array::from_fn(|i| 0xB0 + i as u8);
            let key = stretch(&password_initial(pw), &salt);
            entries.push(vmk_entry(
                [0x33; 16],
                protection::PASSWORD,
                &[
                    entry(entry::PROPERTY, value::UNICODE, &unicode("Contraseña")),
                    stretch_entry(&salt),
                    sealed(&key[..], &mut counter, 0x2000, &vmk),
                ],
            ));
        }
        if o.startup_key {
            let guid = [0x44; 16];
            let ext = seed(4)[..32].to_vec();
            entries.push(vmk_entry(guid, protection::STARTUP_KEY, &[sealed(&ext, &mut counter, 0x2000, &vmk)]));
            // Archivo .BEK: cabecera de metadatos y entrada de clave externa.
            let mut sk = guid.to_vec();
            sk.extend(0x01D9_0000_0000_0000u64.to_le_bytes());
            sk.extend(entry(entry::PROPERTY, value::UNICODE, &unicode("4444.BEK")));
            sk.extend(key_entry(0x2002, &ext));
            let body = entry(entry::STARTUP_KEY, value::EXTERNAL_KEY, &sk);
            let total = (METADATA_HEADER + body.len()) as u32;
            let mut b = Vec::new();
            b.extend(total.to_le_bytes());
            b.extend(1u32.to_le_bytes());
            b.extend((METADATA_HEADER as u32).to_le_bytes());
            b.extend(total.to_le_bytes());
            b.extend(guid);
            b.extend(1u32.to_le_bytes());
            b.extend(0u16.to_le_bytes());
            b.extend(0u16.to_le_bytes());
            b.extend(0x01D9_0000_0000_0000u64.to_le_bytes());
            b.extend(body);
            bek = Some(b);
        }
        entries.push(entry(
            entry::FVEK,
            value::ENCRYPTED_KEY,
            &sealed(&vmk, &mut counter, o.method as u32, &fvek)[ENTRY_HEADER..],
        ));
        let mut vh = vh_off.to_le_bytes().to_vec();
        vh.extend(vh_len.to_le_bytes());
        entries.push(entry(entry::VOLUME_HEADER, value::OFFSET_SIZE, &vh));
        entries.push(entry(entry::DESCRIPTION, value::UNICODE, &unicode("BLOCKSMITH Prueba 29/11/2026")));
        let body: Vec<u8> = entries.concat();
        let encrypted_size = o.encrypted_size.unwrap_or(len);

        // Bloque de metadatos (igual en las tres copias).
        let msize = (METADATA_HEADER + body.len()) as u32;
        let mut block = Vec::new();
        block.extend(VOLUME_SIGNATURE);
        block.extend(((METADATA_AREA / 16) as u16).to_le_bytes());
        block.extend(2u16.to_le_bytes());
        block.extend(4u16.to_le_bytes());
        block.extend(4u16.to_le_bytes());
        block.extend(encrypted_size.to_le_bytes());
        block.extend(0u32.to_le_bytes());
        block.extend(((vh_len / 512) as u32).to_le_bytes());
        offsets.iter().for_each(|x| block.extend(x.to_le_bytes()));
        block.extend(vh_off.to_le_bytes());
        block.extend(msize.to_le_bytes());
        block.extend(1u32.to_le_bytes());
        block.extend((METADATA_HEADER as u32).to_le_bytes());
        block.extend(msize.to_le_bytes());
        block.extend(volume_guid);
        block.extend(counter.to_le_bytes());
        block.extend(o.method.to_le_bytes());
        block.extend(0u16.to_le_bytes());
        block.extend(0x01D9_0000_0000_0000u64.to_le_bytes());
        block.extend(&body);
        assert!(block.len() as u64 <= METADATA_AREA);

        // Datos: cifrados en su sitio (o en claro tras `encrypted_size`) y los
        // primeros sectores, cifrados, en su ubicación reubicada.
        let cipher = SectorCipher::new(
            if matches!(o.method, method::AES128_XTS | method::AES256_XTS) {
                "aes-xts-plain64"
            } else {
                "aes-cbc-eboiv"
            },
            &fvek,
            ss as usize,
            true,
            0,
        )
        .expect("cifrado válido");
        let mut image = plain.to_vec();
        let enc = encrypted_size.min(len) as usize;
        cipher.encrypt_area(0, &mut image[..enc]);
        let mut head = plain[..vh_len as usize].to_vec();
        cipher.encrypt_area(vh_off / ss, &mut head);
        image[vh_off as usize..(vh_off + vh_len) as usize].copy_from_slice(&head);
        let mut expected = plain.to_vec();
        for o in offsets {
            image[o as usize..(o + METADATA_AREA) as usize].fill(0);
            image[o as usize..o as usize + block.len()].copy_from_slice(&block);
            expected[o as usize..(o + METADATA_AREA) as usize].fill(0);
        }
        expected[vh_off as usize..(vh_off + vh_len) as usize].fill(0);
        // Sector de arranque de BitLocker.
        let mut boot = vec![0u8; 512];
        boot[..3].copy_from_slice(&[0xeb, 0x58, 0x90]);
        boot[3..11].copy_from_slice(VOLUME_SIGNATURE);
        boot[11..13].copy_from_slice(&(o.sector_size as u16).to_le_bytes());
        boot[13] = 8;
        boot[21] = 0xf8;
        boot[GUID_OFFSET..GUID_OFFSET + 16].copy_from_slice(&BITLOCKER_GUID);
        for (i, x) in offsets.iter().enumerate() {
            boot[GUID_OFFSET + 16 + 8 * i..GUID_OFFSET + 24 + 8 * i].copy_from_slice(&x.to_le_bytes());
        }
        boot[510] = 0x55;
        boot[511] = 0xaa;
        image[..512].copy_from_slice(&boot);
        Built { image, expected_plain: expected, fvek, bek, metadata_offsets: offsets }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use blocksmith_io::MemoryDevice;

    const RP: &str = "000011-000022-000033-000044-000055-000066-000077-000088";

    #[test]
    fn recovery_password_format() {
        assert_eq!(validate_recovery_password(RP).unwrap()[7], 8);
        let bad = "000011-000022-000034-000044-000055-000066-000077-000088";
        assert_eq!(validate_recovery_password(bad), Err(2));
        assert!(validate_recovery_password("123").is_err());
    }

    fn plain(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 7 % 253) as u8).collect()
    }

    #[test]
    fn every_protector_and_method_unlocks_to_the_same_view() {
        let p = plain(8 << 20);
        for m in [method::AES128_XTS, method::AES256_XTS, method::AES128_CBC, method::AES256_CBC] {
            let b = fixtures::build(
                &p,
                &fixtures::Options {
                    method: m,
                    recovery_password: Some(RP),
                    password: Some("contraseña ñ"),
                    startup_key: true,
                    ..Default::default()
                },
            );
            let dev = MemoryDevice::new(b.image.clone());
            let h = probe(&dev).unwrap().expect("BitLocker");
            assert!(h.copies.iter().all(|c| c.ok));
            let info = h.info();
            assert_eq!(info.keyslots, 3);
            assert!(
                info.protectors.contains(&ProtectorKind::Recovery) && info.protectors.contains(&ProtectorKind::Keyfile)
            );
            for secret in [Secret::new(RP), Secret::new("contraseña ñ"), Secret::new(b.bek.clone().unwrap())] {
                let u = h.unlock(&dev, &secret).unwrap();
                let view = u.device(&dev).read_vec(0, p.len()).unwrap();
                assert!(view == b.expected_plain, "método {m:#x}");
            }
            assert!(matches!(h.unlock(&dev, &Secret::new("otra")), Err(CryptoError::WrongSecret)));
            let wrong_rp = "000011-000022-000033-000044-000055-000066-000077-000099";
            assert!(matches!(h.unlock(&dev, &Secret::new(wrong_rp)), Err(CryptoError::WrongSecret)));
        }
    }

    #[test]
    fn suspended_volumes_and_partial_encryption() {
        let p = plain(8 << 20);
        let b = fixtures::build(
            &p,
            &fixtures::Options { clear_key: true, encrypted_size: Some(5 << 20), ..Default::default() },
        );
        let dev = MemoryDevice::new(b.image.clone());
        let h = probe(&dev).unwrap().unwrap();
        assert!(h.info().protectors.contains(&ProtectorKind::ClearKey));
        assert!(h.info().cipher.contains("a medias"));
        let u = h.unlock(&dev, &Secret::new(Vec::new())).unwrap();
        assert!(u.device(&dev).read_vec(0, p.len()).unwrap() == b.expected_plain);
    }

    #[test]
    fn damaged_metadata_copies_are_reported_and_repaired() {
        let p = plain(8 << 20);
        let b = fixtures::build(&p, &fixtures::Options { recovery_password: Some(RP), ..Default::default() });
        let mut img = b.image.clone();
        let o = b.metadata_offsets[0] as usize;
        img[o + 200..o + 260].fill(0xEE);
        let dev = MemoryDevice::new(img.clone());
        let h = probe(&dev).unwrap().unwrap();
        assert!(!h.copies[0].ok && h.copies[1].ok && h.copies[2].ok, "{:?}", h.copies);
        assert!(!h.info().header_ok);
        h.unlock(&dev, &Secret::new(RP)).unwrap();
        for (off, data) in h.repair_writes().unwrap() {
            img[off as usize..off as usize + data.len()].copy_from_slice(&data);
        }
        assert!(img == b.image, "la copia reparada queda igual que las otras");
        assert!(probe(&MemoryDevice::new(img)).unwrap().unwrap().repair_writes().is_none());
    }

    #[test]
    fn not_bitlocker() {
        assert!(probe(&MemoryDevice::new(vec![0u8; 1 << 20])).unwrap().is_none());
    }
}
