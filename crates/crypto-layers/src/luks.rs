//! LUKS1 y LUKS2 (especificaciones públicas «LUKS On-Disk Format Specification»
//! 1.2.3 y «LUKS2 On-Disk Format Specification»).
//!
//! - LUKS1: cabecera binaria de 592 bytes al principio, sin copia.
//! - LUKS2: cabecera binaria de 4096 bytes seguida de metadatos JSON; hay dos copias
//!   (la primaria en 0 y la secundaria justo después, en `hdr_size`), cada una con su
//!   suma SHA-256 y un número de secuencia. Los keyslots viven en un área aparte.
//!
//! El desbloqueo deriva una clave del secreto (PBKDF2 o Argon2), descifra el material
//! del keyslot, lo reúne con AF-merge y lo comprueba contra el digest de la cabecera.

use std::sync::Arc;

use base64::Engine;
use blocksmith_io::endian::{be_u16, be_u32, be_u64};
use blocksmith_io::BlockDevice;
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use zeroize::Zeroizing;

use crate::cipher::SectorCipher;
use crate::device::UnlockedLayer;
use crate::kdf::{af_merge, HashAlg, Kdf};
use crate::{CryptoError, EncryptionInfo, HeaderCopy, ProtectorKind, SchemeKind, Secret};

pub const MAGIC: &[u8; 6] = b"LUKS\xba\xbe";
/// Magic de la cabecera secundaria de LUKS2.
pub const MAGIC_SECONDARY: &[u8; 6] = b"SKUL\xba\xbe";

const LUKS1_KEYSLOT_ENABLED: u32 = 0x00AC_71F3;
const LUKS2_BIN_SIZE: usize = 4096;
/// Tamaños posibles del área de cabecera de LUKS2 (binaria + JSON): donde puede estar
/// la copia secundaria si la primaria no se puede leer.
const LUKS2_HDR_SIZES: [u64; 9] =
    [16 << 10, 32 << 10, 64 << 10, 128 << 10, 256 << 10, 512 << 10, 1 << 20, 2 << 20, 4 << 20];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Version {
    V1,
    V2,
}

#[derive(Debug, Clone)]
pub struct Keyslot {
    pub index: u32,
    pub kdf: Kdf,
    /// Tamaño de la clave de volumen que guarda (bytes).
    pub key_size: usize,
    pub area_offset: u64,
    /// Cifrado del área del keyslot y longitud de la clave que lo descifra.
    pub area_cipher: String,
    pub area_key_size: usize,
    pub stripes: usize,
    pub af_hash: HashAlg,
    /// LUKS2: 0 = no se usa al probar contraseñas, 1 = normal, 2 = preferente.
    pub priority: u8,
}

#[derive(Debug, Clone)]
struct KeyDigest {
    hash: HashAlg,
    iterations: u32,
    salt: Vec<u8>,
    digest: Vec<u8>,
    keyslots: Vec<u32>,
}

#[derive(Debug, Clone)]
pub struct Segment {
    pub offset: u64,
    /// `None` = hasta el final del dispositivo.
    pub size: Option<u64>,
    pub cipher: String,
    pub sector_size: usize,
    pub iv_tweak: u64,
}

/// Cabecera LUKS leída y validada.
#[derive(Debug, Clone)]
pub struct Header {
    pub version: Version,
    pub uuid: String,
    pub label: Option<String>,
    pub keyslots: Vec<Keyslot>,
    pub segment: Segment,
    digests: Vec<KeyDigest>,
    /// LUKS2: tamaño de cada copia de la cabecera (binaria + JSON).
    pub hdr_size: u64,
    /// Final del área de metadatos (cabeceras y keyslots).
    pub metadata_end: u64,
    pub copies: Vec<HeaderCopy>,
    /// LUKS2: copia usada (0 = primaria, 1 = secundaria) y bytes de esa copia.
    good_copy: Option<(usize, Vec<u8>)>,
    pub tokens: Vec<String>,
}

fn cstr(b: &[u8]) -> String {
    let end = b.iter().position(|c| *c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).trim().to_string()
}

fn bad(msg: impl Into<String>) -> CryptoError {
    CryptoError::BadHeader(msg.into())
}

// ── LUKS1 ───────────────────────────────────────────────────────────────────

fn parse_v1(dev: &dyn BlockDevice, b: &[u8]) -> Result<Header, CryptoError> {
    let cipher = format!("{}-{}", cstr(&b[8..40]), cstr(&b[40..72]));
    let hash = HashAlg::parse(&cstr(&b[72..104]))?;
    let payload = be_u32(b, 104) as u64 * 512;
    let key_bytes = be_u32(b, 108) as usize;
    if !(16..=64).contains(&key_bytes) {
        return Err(bad(format!("longitud de clave imposible ({key_bytes} bytes)")));
    }
    let mut keyslots = Vec::new();
    let mut metadata_end = 592u64;
    for i in 0..8 {
        let o = 208 + 48 * i;
        let stripes = be_u32(b, o + 44) as usize;
        let km = be_u32(b, o + 40) as u64 * 512;
        if be_u32(b, o) != LUKS1_KEYSLOT_ENABLED {
            continue;
        }
        if stripes == 0 || stripes > 100_000 {
            return Err(bad(format!("keyslot {i}: {stripes} franjas")));
        }
        metadata_end = metadata_end.max(km + (key_bytes * stripes).div_ceil(512) as u64 * 512);
        keyslots.push(Keyslot {
            index: i as u32,
            kdf: Kdf::Pbkdf2 { hash, iterations: be_u32(b, o + 4), salt: b[o + 8..o + 40].to_vec() },
            key_size: key_bytes,
            area_offset: km,
            area_cipher: cipher.clone(),
            area_key_size: key_bytes,
            stripes,
            af_hash: hash,
            priority: 1,
        });
    }
    // Una copia de seguridad de la cabecera acaba antes de los datos: no es un error.
    Ok(Header {
        version: Version::V1,
        uuid: cstr(&b[168..208]),
        label: None,
        keyslots,
        segment: Segment { offset: payload, size: None, cipher, sector_size: 512, iv_tweak: 0 },
        digests: vec![KeyDigest {
            hash,
            iterations: be_u32(b, 164),
            salt: b[132..164].to_vec(),
            digest: b[112..132].to_vec(),
            keyslots: (0..8).collect(),
        }],
        hdr_size: 592,
        metadata_end: metadata_end.max(payload.min(dev.len())),
        copies: vec![HeaderCopy {
            label: "Cabecera".into(),
            offset: 0,
            ok: true,
            detail: Some(
                "LUKS1 no guarda copia de la cabecera: solo se puede restaurar desde una copia de seguridad".into(),
            ),
        }],
        good_copy: None,
        tokens: vec![],
    })
}

// ── LUKS2 ───────────────────────────────────────────────────────────────────

/// Resultado de validar una copia de la cabecera LUKS2.
struct Copy2 {
    offset: u64,
    bytes: Vec<u8>,
    seqid: u64,
    json: Value,
}

fn checksum_v2(bytes: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(&bytes[..448]);
    h.update([0u8; 64]);
    h.update(&bytes[512..]);
    h.finalize().into()
}

/// Lee y valida la copia de la cabecera LUKS2 que hay en `offset`.
fn read_copy_v2(dev: &dyn BlockDevice, offset: u64, secondary: bool) -> Result<Copy2, String> {
    if offset + LUKS2_BIN_SIZE as u64 > dev.len() {
        return Err("fuera del dispositivo".into());
    }
    let bin = dev.read_vec(offset, LUKS2_BIN_SIZE).map_err(|e| e.to_string())?;
    let magic = if secondary { MAGIC_SECONDARY } else { MAGIC };
    if &bin[..6] != magic {
        return Err("no hay firma LUKS2".into());
    }
    if be_u16(&bin, 6) != 2 {
        return Err(format!("versión {}", be_u16(&bin, 6)));
    }
    let hdr_size = be_u64(&bin, 8);
    if !LUKS2_HDR_SIZES.contains(&hdr_size) {
        return Err(format!("tamaño de cabecera no válido ({hdr_size})"));
    }
    if be_u64(&bin, 256) != offset {
        return Err(format!("la copia indica estar en {} y está en {offset}", be_u64(&bin, 256)));
    }
    if cstr(&bin[72..104]) != "sha256" {
        return Err(format!("suma «{}» no soportada", cstr(&bin[72..104])));
    }
    if offset + hdr_size > dev.len() {
        return Err("metadatos fuera del dispositivo".into());
    }
    let bytes = dev.read_vec(offset, hdr_size as usize).map_err(|e| e.to_string())?;
    if checksum_v2(&bytes)[..] != bytes[448..480] {
        return Err("la suma de comprobación no coincide".into());
    }
    let json_bytes = &bytes[LUKS2_BIN_SIZE..];
    let end = json_bytes.iter().position(|c| *c == 0).unwrap_or(json_bytes.len());
    let json: Value = serde_json::from_slice(&json_bytes[..end]).map_err(|e| format!("JSON no válido: {e}"))?;
    Ok(Copy2 { offset, seqid: be_u64(&bin, 16), bytes, json })
}

fn num(v: &Value, what: &str) -> Result<u64, CryptoError> {
    match v {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
    .ok_or_else(|| bad(format!("campo «{what}» no válido")))
}

fn text<'v>(v: &'v Value, what: &str) -> Result<&'v str, CryptoError> {
    v.as_str().ok_or_else(|| bad(format!("campo «{what}» no válido")))
}

fn b64(v: &Value, what: &str) -> Result<Vec<u8>, CryptoError> {
    base64::engine::general_purpose::STANDARD
        .decode(text(v, what)?)
        .map_err(|_| bad(format!("campo «{what}» no es base64")))
}

/// (keyslots, segmento de datos, digests, tipos de token, tamaño del área de keyslots)
type ParsedJson = (Vec<Keyslot>, Segment, Vec<KeyDigest>, Vec<String>, u64);

fn parse_json_v2(j: &Value) -> Result<ParsedJson, CryptoError> {
    let empty = serde_json::Map::new();
    let obj = |k: &str| j.get(k).and_then(Value::as_object).unwrap_or(&empty);
    if let Some(req) = j.pointer("/config/requirements/mandatory").and_then(Value::as_array) {
        if !req.is_empty() {
            return Err(CryptoError::Unsupported(
                "el volumen tiene una operación de LUKS2 a medias (p. ej. un recifrado): termínala con cryptsetup",
            ));
        }
    }
    let mut keyslots = Vec::new();
    for (k, ks) in obj("keyslots") {
        if ks.get("type").and_then(Value::as_str) != Some("luks2") {
            continue;
        }
        let kdf_v = &ks["kdf"];
        let kdf = match text(&kdf_v["type"], "kdf.type")? {
            "pbkdf2" => Kdf::Pbkdf2 {
                hash: HashAlg::parse(text(&kdf_v["hash"], "kdf.hash")?)?,
                iterations: num(&kdf_v["iterations"], "kdf.iterations")? as u32,
                salt: b64(&kdf_v["salt"], "kdf.salt")?,
            },
            t @ ("argon2i" | "argon2id") => Kdf::Argon2 {
                id: t == "argon2id",
                time: num(&kdf_v["time"], "kdf.time")? as u32,
                memory_kib: num(&kdf_v["memory"], "kdf.memory")? as u32,
                cpus: num(&kdf_v["cpus"], "kdf.cpus")? as u32,
                salt: b64(&kdf_v["salt"], "kdf.salt")?,
            },
            _ => continue,
        };
        let af = &ks["af"];
        let area = &ks["area"];
        if af["type"].as_str() != Some("luks1") || area["type"].as_str() != Some("raw") {
            continue;
        }
        keyslots.push(Keyslot {
            index: k.parse().map_err(|_| bad("índice de keyslot no válido"))?,
            kdf,
            key_size: num(&ks["key_size"], "key_size")? as usize,
            area_offset: num(&area["offset"], "area.offset")?,
            area_cipher: text(&area["encryption"], "area.encryption")?.to_string(),
            area_key_size: num(&area["key_size"], "area.key_size")? as usize,
            stripes: num(&af["stripes"], "af.stripes")? as usize,
            af_hash: HashAlg::parse(text(&af["hash"], "af.hash")?)?,
            priority: ks.get("priority").and_then(Value::as_u64).unwrap_or(1) as u8,
        });
    }
    keyslots.sort_by_key(|k| (std::cmp::Reverse(k.priority), k.index));
    let segs: Vec<&Value> = obj("segments").values().collect();
    let [seg] = segs.as_slice() else {
        return Err(CryptoError::Unsupported("LUKS2 con varios segmentos de datos (recifrado a medias)"));
    };
    if seg["type"].as_str() != Some("crypt") {
        return Err(CryptoError::Unsupported("segmento de datos LUKS2 sin cifrar"));
    }
    if seg.get("integrity").is_some() {
        return Err(CryptoError::Unsupported("LUKS2 con integridad autenticada (dm-integrity)"));
    }
    let segment = Segment {
        offset: num(&seg["offset"], "segment.offset")?,
        size: match &seg["size"] {
            Value::String(s) if s == "dynamic" => None,
            v => Some(num(v, "segment.size")?),
        },
        cipher: text(&seg["encryption"], "segment.encryption")?.to_string(),
        sector_size: num(&seg["sector_size"], "segment.sector_size")? as usize,
        iv_tweak: seg.get("iv_tweak").map(|v| num(v, "iv_tweak")).transpose()?.unwrap_or(0),
    };
    let mut digests = Vec::new();
    for d in obj("digests").values() {
        if d["type"].as_str() != Some("pbkdf2") {
            continue;
        }
        digests.push(KeyDigest {
            hash: HashAlg::parse(text(&d["hash"], "digest.hash")?)?,
            iterations: num(&d["iterations"], "digest.iterations")? as u32,
            salt: b64(&d["salt"], "digest.salt")?,
            digest: b64(&d["digest"], "digest.digest")?,
            keyslots: d["keyslots"]
                .as_array()
                .map(|a| a.iter().filter_map(|v| v.as_str()?.parse().ok()).collect())
                .unwrap_or_default(),
        });
    }
    let tokens = obj("tokens").values().filter_map(|t| t["type"].as_str().map(str::to_string)).collect();
    let keyslots_size = j.pointer("/config/keyslots_size").map(|v| num(v, "keyslots_size")).transpose()?.unwrap_or(0);
    Ok((keyslots, segment, digests, tokens, keyslots_size))
}

fn parse_v2(dev: &dyn BlockDevice) -> Result<Header, CryptoError> {
    // Copia primaria y, a partir de su tamaño (o probando los tamaños posibles), secundaria.
    let primary = read_copy_v2(dev, 0, false);
    let candidates: Vec<u64> = match &primary {
        Ok(p) => vec![be_u64(&p.bytes, 8)],
        Err(_) => LUKS2_HDR_SIZES.to_vec(),
    };
    let mut secondary = Err("no se encontró".to_string());
    for off in candidates {
        secondary = read_copy_v2(dev, off, true);
        if secondary.is_ok() {
            break;
        }
    }
    let hdr_size = match (&primary, &secondary) {
        (Ok(p), _) => p.bytes.len() as u64,
        (_, Ok(s)) => s.offset,
        _ => return Err(bad("ninguna de las dos copias de la cabecera LUKS2 es válida")),
    };
    let copies = vec![
        HeaderCopy {
            label: "Cabecera primaria".into(),
            offset: 0,
            ok: primary.is_ok(),
            detail: primary
                .as_ref()
                .err()
                .cloned()
                .or_else(|| primary.as_ref().ok().map(|c| format!("secuencia {}", c.seqid))),
        },
        HeaderCopy {
            label: "Cabecera secundaria".into(),
            offset: hdr_size,
            ok: secondary.is_ok(),
            detail: secondary
                .as_ref()
                .err()
                .cloned()
                .or_else(|| secondary.as_ref().ok().map(|c| format!("secuencia {}", c.seqid))),
        },
    ];
    // Si las dos son válidas se usa la más reciente.
    let (idx, good) = match (primary, secondary) {
        (Ok(p), Ok(s)) if s.seqid > p.seqid => (1, s),
        (Ok(p), _) => (0, p),
        (Err(_), Ok(s)) => (1, s),
        (Err(_), Err(_)) => unreachable!(),
    };
    let (keyslots, segment, digests, tokens, keyslots_size) = parse_json_v2(&good.json)?;
    let mut copies = copies;
    if copies[0].ok && copies[1].ok {
        let other = if idx == 0 { 1 } else { 0 };
        if copies[0].detail != copies[1].detail {
            copies[other].ok = false;
            copies[other].detail = Some("es más antigua que la otra copia".into());
        }
    }
    let bin = &good.bytes;
    Ok(Header {
        version: Version::V2,
        uuid: cstr(&bin[168..208]),
        label: Some(cstr(&bin[24..72])).filter(|s| !s.is_empty()),
        keyslots,
        metadata_end: (2 * hdr_size + keyslots_size).max(segment.offset.min(dev.len())),
        segment,
        digests,
        hdr_size,
        copies,
        good_copy: Some((idx, good.bytes)),
        tokens,
    })
}

// ── API ─────────────────────────────────────────────────────────────────────

/// Busca una cabecera LUKS al principio del dispositivo (o la copia secundaria de
/// LUKS2 si la primaria está dañada). `Ok(None)` si no hay LUKS.
pub fn probe(dev: &dyn BlockDevice) -> Result<Option<Header>, CryptoError> {
    if dev.len() < 4096 {
        return Ok(None);
    }
    let b = dev.read_vec(0, 592)?;
    if &b[..6] == MAGIC {
        return match be_u16(&b, 6) {
            1 => parse_v1(dev, &b).map(Some),
            2 => parse_v2(dev).map(Some),
            v => Err(bad(format!("versión de LUKS desconocida ({v})"))),
        };
    }
    // Primaria ilegible: ¿queda la secundaria de LUKS2?
    for off in LUKS2_HDR_SIZES {
        if off + 8 <= dev.len() && &dev.read_vec(off, 6)?[..] == MAGIC_SECONDARY {
            return parse_v2(dev).map(Some);
        }
    }
    Ok(None)
}

impl Header {
    pub fn scheme(&self) -> SchemeKind {
        match self.version {
            Version::V1 => SchemeKind::Luks1,
            Version::V2 => SchemeKind::Luks2,
        }
    }

    pub fn info(&self) -> EncryptionInfo {
        let mut protectors = Vec::new();
        if !self.keyslots.is_empty() {
            protectors.push(ProtectorKind::Password);
            protectors.push(ProtectorKind::Keyfile);
        }
        if self.tokens.iter().any(|t| t.contains("tpm2")) {
            protectors.push(ProtectorKind::Tpm);
        }
        EncryptionInfo {
            scheme: self.scheme(),
            cipher: format!(
                "{} ({} bits, sectores de {} B)",
                self.segment.cipher,
                self.keyslots.first().map(|k| k.key_size * 8).unwrap_or(0),
                self.segment.sector_size
            ),
            header_ok: self.copies.first().is_some_and(|c| c.ok),
            backup_headers_ok: self.copies.iter().skip(1).all(|c| c.ok) && self.copies.len() > 1,
            protectors,
            uuid: Some(self.uuid.clone()).filter(|u| !u.is_empty()),
            label: self.label.clone(),
            keyslots: self.keyslots.len() as u32,
            data_offset: self.segment.offset,
            copies: self.copies.clone(),
        }
    }

    /// Prueba el secreto en cada keyslot y devuelve la capa desbloqueada.
    pub fn unlock(&self, dev: &dyn BlockDevice, secret: &Secret) -> Result<UnlockedLayer, CryptoError> {
        let key = self.volume_key(dev, secret)?;
        let seg = &self.segment;
        let available = dev.len().saturating_sub(seg.offset);
        let len = seg.size.unwrap_or(available).min(available);
        let len = len - len % seg.sector_size as u64;
        // Como dm-crypt con LUKS2, el IV cuenta sectores de 512 bytes aunque el sector
        // de cifrado sea mayor (comprobado contra volúmenes cifrados por cryptsetup).
        let cipher = SectorCipher::new(&seg.cipher, &key, seg.sector_size, false, seg.iv_tweak)?;
        Ok(UnlockedLayer { scheme: self.scheme(), data_offset: seg.offset, data_len: len, cipher: Arc::new(cipher) })
    }

    fn volume_key(&self, dev: &dyn BlockDevice, secret: &Secret) -> Result<Zeroizing<Vec<u8>>, CryptoError> {
        if self.keyslots.is_empty() {
            return Err(bad("no hay ningún keyslot activo"));
        }
        for ks in self.keyslots.iter().filter(|k| k.priority > 0) {
            let derived = ks.kdf.derive(secret.expose(), ks.area_key_size)?;
            let len = ks.key_size * ks.stripes;
            let padded = len.div_ceil(512) * 512;
            if ks.area_offset + padded as u64 > dev.len() {
                continue;
            }
            let mut material = Zeroizing::new(dev.read_vec(ks.area_offset, padded)?);
            SectorCipher::new(&ks.area_cipher, &derived, 512, false, 0)?.decrypt_area(0, &mut material);
            let candidate = af_merge(&material[..len], ks.key_size, ks.stripes, ks.af_hash);
            for d in self.digests.iter().filter(|d| self.version == Version::V1 || d.keyslots.contains(&ks.index)) {
                let mut check = Zeroizing::new(vec![0u8; d.digest.len()]);
                d.hash.pbkdf2(&candidate, &d.salt, d.iterations, &mut check);
                if check[..] == d.digest[..] {
                    return Ok(candidate);
                }
            }
        }
        Err(CryptoError::WrongSecret)
    }

    /// Escrituras que restauran la copia dañada de la cabecera LUKS2 a partir de la
    /// buena. `None` si no hay nada que reparar o no es posible (LUKS1, o las dos dañadas).
    pub fn repair_writes(&self) -> Option<Vec<(u64, Vec<u8>)>> {
        let (good_idx, good) = self.good_copy.as_ref()?;
        let bad_idx = self.copies.iter().position(|c| !c.ok)?;
        if bad_idx == *good_idx {
            return None;
        }
        let target = self.copies[bad_idx].offset;
        let mut bytes = good.clone();
        bytes[..6].copy_from_slice(if bad_idx == 0 { MAGIC } else { MAGIC_SECONDARY });
        bytes[256..264].copy_from_slice(&target.to_be_bytes());
        // Cada copia lleva su propia sal (aleatoria, 64 bytes).
        getrandom::fill(&mut bytes[104..168]).ok()?;
        bytes[448..512].fill(0);
        let sum = checksum_v2(&bytes);
        bytes[448..480].copy_from_slice(&sum);
        Some(vec![(target, bytes)])
    }
}

/// Valida una copia de seguridad de cabecera (la que produce `cryptsetup
/// luksHeaderBackup`: cabeceras y área de keyslots). Devuelve la cabecera que contiene.
pub fn inspect_backup(bytes: &[u8]) -> Result<Header, CryptoError> {
    let dev = blocksmith_io::MemoryDevice::new(bytes.to_vec());
    let h = probe(&dev)?.ok_or_else(|| bad("el archivo no contiene una cabecera LUKS"))?;
    if h.copies.iter().any(|c| !c.ok) {
        return Err(bad("la copia de seguridad también está dañada"));
    }
    if (bytes.len() as u64) < h.metadata_end.min(h.segment.offset) {
        return Err(bad("la copia de seguridad está incompleta: faltan los keyslots"));
    }
    Ok(h)
}

#[cfg(test)]
mod tests {
    use super::*;
    use blocksmith_io::MemoryDevice;

    #[test]
    fn not_luks() {
        assert!(probe(&MemoryDevice::new(vec![0u8; 1 << 20])).unwrap().is_none());
        assert!(probe(&MemoryDevice::new(vec![0u8; 100])).unwrap().is_none());
    }

    #[test]
    fn luks2_checksum_covers_everything_but_its_field() {
        let mut a = vec![7u8; 16384];
        let s1 = checksum_v2(&a);
        a[448] = 0;
        assert_eq!(checksum_v2(&a), s1, "el campo de la suma no cuenta");
        a[5000] = 1;
        assert_ne!(checksum_v2(&a), s1);
    }
}
