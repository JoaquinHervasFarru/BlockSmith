//! Journal jbd2 (big endian): estado del journal y reproducción de las transacciones
//! confirmadas, calculada como bloques nuevos sin escribir nada.
//!
//! Formato según la documentación del kernel («Journal (jbd2)»): superbloque del
//! journal, bloques descriptores con etiquetas, bloques de datos, bloques de
//! revocación y bloques de confirmación, con sumas v2/v3 opcionales.

use std::collections::{BTreeMap, HashMap};

use blocksmith_io::endian::{be_u16, be_u32};

use crate::checksum::crc32c;
use crate::extents::Run;
use crate::inode::ino;
use crate::superblock::{incompat, OFFSET as SB_OFFSET};
use crate::Ext4;

pub const MAGIC: u32 = 0xC03B_3998;

mod block_type {
    pub const DESCRIPTOR: u32 = 1;
    pub const COMMIT: u32 = 2;
    pub const SUPER_V1: u32 = 3;
    pub const SUPER_V2: u32 = 4;
    pub const REVOKE: u32 = 5;
}

pub mod feature {
    /// Suma v1: CRC32 de descriptores y datos en el bloque de confirmación.
    pub const COMPAT_CHECKSUM: u32 = 0x1;
    pub const INCOMPAT_REVOKE: u32 = 0x1;
    pub const INCOMPAT_64BIT: u32 = 0x2;
    pub const INCOMPAT_ASYNC_COMMIT: u32 = 0x4;
    pub const INCOMPAT_CSUM_V2: u32 = 0x8;
    pub const INCOMPAT_CSUM_V3: u32 = 0x10;
    pub const INCOMPAT_FAST_COMMIT: u32 = 0x20;
    pub const INCOMPAT_KNOWN: u32 =
        INCOMPAT_REVOKE | INCOMPAT_64BIT | INCOMPAT_ASYNC_COMMIT | INCOMPAT_CSUM_V2 | INCOMPAT_CSUM_V3;
}

mod tag_flag {
    pub const ESCAPE: u32 = 1;
    pub const SAME_UUID: u32 = 2;
    pub const LAST_TAG: u32 = 8;
}

#[derive(Debug, Clone)]
pub struct JournalSuper {
    pub version: u32,
    pub block_size: u32,
    pub max_len: u32,
    pub first: u32,
    pub sequence: u32,
    /// Primer bloque del registro pendiente; 0 si el journal está vacío.
    pub start: u32,
    pub errno: i32,
    pub feature_compat: u32,
    pub feature_incompat: u32,
    pub uuid: [u8; 16],
    pub checksum: u32,
}

impl JournalSuper {
    fn has(&self, f: u32) -> bool {
        self.feature_incompat & f != 0
    }
    /// Sumas v2 o v3 (crc32c) en descriptores, confirmaciones y etiquetas.
    pub fn csum_v23(&self) -> bool {
        self.has(feature::INCOMPAT_CSUM_V2) || self.has(feature::INCOMPAT_CSUM_V3)
    }
    fn tag_bytes(&self) -> usize {
        if self.has(feature::INCOMPAT_CSUM_V3) {
            return 16;
        }
        let sz = 12 + if self.has(feature::INCOMPAT_CSUM_V2) { 2 } else { 0 };
        if self.has(feature::INCOMPAT_64BIT) {
            sz
        } else {
            sz - 4
        }
    }
    fn csum_seed(&self) -> u32 {
        crc32c(!0, &self.uuid)
    }
}

pub fn parse(b: &[u8]) -> Option<JournalSuper> {
    if b.len() < 0x100 || be_u32(b, 0) != MAGIC {
        return None;
    }
    let version = match be_u32(b, 4) {
        block_type::SUPER_V1 => 1,
        block_type::SUPER_V2 => 2,
        _ => return None,
    };
    let v2 = |o: usize| if version == 2 { be_u32(b, o) } else { 0 };
    Some(JournalSuper {
        version,
        block_size: be_u32(b, 0xC),
        max_len: be_u32(b, 0x10),
        first: be_u32(b, 0x14),
        sequence: be_u32(b, 0x18),
        start: be_u32(b, 0x1C),
        errno: be_u32(b, 0x20) as i32,
        feature_compat: v2(0x24),
        feature_incompat: v2(0x28),
        uuid: if version == 2 { b[0x30..0x40].try_into().expect("16 bytes") } else { [0; 16] },
        checksum: v2(0xFC),
    })
}

/// Suma del superbloque del journal (v2/v3): crc32c de los 1024 bytes con el campo a cero.
fn super_checksum(b: &[u8]) -> u32 {
    let mut c = b[..1024].to_vec();
    c[0xFC..0x100].fill(0);
    crc32c(!0, &c)
}

/// Suma de la cola de un bloque descriptor o de revocación (últimos 4 bytes).
fn tail_ok(js: &JournalSuper, b: &[u8]) -> bool {
    let n = b.len();
    let mut c = b.to_vec();
    c[n - 4..].fill(0);
    crc32c(js.csum_seed(), &c) == be_u32(b, n - 4)
}

/// CRC32 «big endian» (polinomio 0x04C11DB7, sin reflejar ni invertir), el de las sumas v1.
fn crc32_be(mut crc: u32, data: &[u8]) -> u32 {
    for &byte in data {
        crc ^= (byte as u32) << 24;
        for _ in 0..8 {
            crc = if crc & 0x8000_0000 != 0 { (crc << 1) ^ 0x04C1_1DB7 } else { crc << 1 };
        }
    }
    crc
}

/// Suma v1 del bloque de confirmación: tipo CRC32 (1) de 4 bytes con la suma calculada, o
/// los tres campos a cero (sin suma).
fn commit_v1_ok(b: &[u8], sum: u32) -> bool {
    let (kind, size, found) = (b[0xC], b[0xD], be_u32(b, 0x10));
    (kind == 1 && size == 4 && found == sum) || (kind == 0 && size == 0 && found == 0)
}

fn commit_ok(js: &JournalSuper, b: &[u8]) -> bool {
    let mut c = b.to_vec();
    c[0x10..0x14].fill(0);
    crc32c(js.csum_seed(), &c) == be_u32(b, 0x10)
}

/// Qué se haría al reproducir el journal.
#[derive(Debug, Clone, Default)]
pub struct Replay {
    /// Bloque del volumen → contenido final (incluye el superbloque del journal vaciado
    /// y el del volumen sin la marca de recuperación pendiente).
    pub blocks: BTreeMap<u64, Vec<u8>>,
    /// Transacciones confirmadas que se aplican (primera, número).
    pub first_transaction: u32,
    pub transactions: u32,
    /// Bloques de datos copiados del journal (con repeticiones) y los omitidos por revocación.
    pub blocks_replayed: u64,
    pub blocks_revoked: u64,
    /// Bloques con la suma de su etiqueta incorrecta: no se aplican (como hace el kernel).
    pub bad_block_checksums: Vec<u64>,
    /// Había una transacción final sin confirmar (se descarta, como al montar).
    pub discarded_uncommitted: bool,
    /// El journal tenía datos sin la marca de recuperación: se vacía sin aplicarlos,
    /// igual que hace el kernel al montar.
    pub wiped_without_replay: bool,
}

/// Una transacción tal como aparece en el registro.
#[derive(Default)]
struct Txn {
    seq: u32,
    /// (bloque del volumen, bloque lógico del journal, flags, suma de la etiqueta)
    blocks: Vec<(u64, u32, u32, u32)>,
    revokes: Vec<u64>,
    committed: bool,
}

/// Lector del journal por bloques lógicos.
struct Log<'a, 'b> {
    fs: &'a Ext4<'b>,
    runs: Vec<Run>,
    js: JournalSuper,
    /// Último bloque lógico del registro + 1 (sin el área de fast commit).
    last: u32,
}

impl Log<'_, '_> {
    fn physical(&self, logical: u32) -> Option<u64> {
        let l = logical as u64;
        self.runs.iter().find(|r| l >= r.logical && l < r.logical + r.len as u64).map(|r| r.physical + (l - r.logical))
    }
    fn read(&self, logical: u32) -> Result<Vec<u8>, String> {
        let p = self.physical(logical).ok_or_else(|| format!("el bloque {logical} del journal no está asignado"))?;
        self.fs.block(p)
    }
    fn next(&self, l: u32) -> u32 {
        if l + 1 >= self.last {
            self.js.first
        } else {
            l + 1
        }
    }
}

/// Calcula la reproducción del journal interno. `Ok(None)` si no hay nada pendiente.
pub fn plan_replay(fs: &Ext4) -> Result<Option<Replay>, String> {
    let sb = &fs.sb;
    if !sb.has_compat(crate::superblock::compat::HAS_JOURNAL) {
        return Ok(None);
    }
    if sb.has_incompat(incompat::JOURNAL_DEV) || sb.journal_inum != ino::JOURNAL {
        return Err("el journal está en un dispositivo externo".into());
    }
    let jinode = fs.inode(ino::JOURNAL)?;
    let map = fs.file_map(&jinode);
    if !map.problems.is_empty() || map.runs.is_empty() {
        return Err("el mapa de bloques del journal está dañado".into());
    }
    let jsb_phys =
        map.runs.iter().find(|r| r.logical == 0).map(|r| r.physical).ok_or("falta el superbloque del journal")?;
    let jraw = fs.block(jsb_phys)?;
    let js = parse(&jraw).ok_or("el superbloque del journal no es válido")?;
    let needs_recovery = sb.has_incompat(incompat::RECOVER);
    if !needs_recovery && js.start == 0 {
        return Ok(None);
    }
    if js.block_size != sb.block_size {
        return Err(format!("el journal usa bloques de {} bytes y el volumen de {}", js.block_size, sb.block_size));
    }
    if js.version == 2 && js.csum_v23() && js.checksum != super_checksum(&jraw) {
        return Err("la suma del superbloque del journal no coincide".into());
    }
    if js.has(feature::INCOMPAT_FAST_COMMIT) && js.start != 0 {
        return Err("el journal usa «fast commit», que aún no se reproduce".into());
    }
    let unknown = js.feature_incompat & !feature::INCOMPAT_KNOWN & !feature::INCOMPAT_FAST_COMMIT;
    if unknown != 0 {
        return Err(format!("funciones del journal desconocidas ({unknown:#x})"));
    }
    if js.first == 0 || js.first >= js.max_len || (js.start != 0 && (js.start < js.first || js.start >= js.max_len)) {
        return Err("la geometría del journal no es válida".into());
    }

    let mut out = Replay { first_transaction: js.sequence, ..Default::default() };
    let log = Log { fs, runs: map.runs.clone(), last: js.max_len, js: js.clone() };
    let mut end_seq = js.sequence;
    if js.start != 0 && !needs_recovery {
        // Datos sin la marca: el kernel vacía el journal sin aplicarlos.
        out.wiped_without_replay = true;
    } else if js.start != 0 {
        let txns = scan(&log, &mut out)?;
        // Como el kernel: la siguiente transacción salta un número tras la recuperación.
        end_seq = txns.last().map(|t| t.seq.wrapping_add(1)).unwrap_or(js.sequence).wrapping_add(1);
        apply(&log, &txns, &mut out)?;
    }

    // Journal vacío: sin registro pendiente y con la secuencia siguiente.
    let mut j = jraw.clone();
    j[0x1C..0x20].copy_from_slice(&0u32.to_be_bytes());
    j[0x18..0x1C].copy_from_slice(&end_seq.to_be_bytes());
    if js.version == 2 && js.csum_v23() {
        let c = super_checksum(&j);
        j[0xFC..0x100].copy_from_slice(&c.to_be_bytes());
    }
    out.blocks.insert(jsb_phys, j);

    // Superbloque del volumen (el reproducido, si el journal lo traía) sin la marca.
    let bs = sb.block_size as u64;
    let sb_block = SB_OFFSET / bs;
    let within = (SB_OFFSET % bs) as usize;
    let mut blk = match out.blocks.get(&sb_block) {
        Some(b) => b.clone(),
        None => fs.block(sb_block)?,
    };
    let raw = &mut blk[within..within + 1024];
    let inc = u32::from_le_bytes(raw[0x60..0x64].try_into().expect("4")) & !incompat::RECOVER;
    raw[0x60..0x64].copy_from_slice(&inc.to_le_bytes());
    if u32::from_le_bytes(raw[0x64..0x68].try_into().expect("4")) & crate::superblock::ro_compat::METADATA_CSUM != 0 {
        let c = crc32c(!0, &raw[..0x3FC]);
        raw[0x3FC..0x400].copy_from_slice(&c.to_le_bytes());
    }
    out.blocks.insert(sb_block, blk);
    Ok(Some(out))
}

/// Recorre el registro desde `start` y devuelve las transacciones confirmadas, en orden.
fn scan(log: &Log, out: &mut Replay) -> Result<Vec<Txn>, String> {
    let js = &log.js;
    let bs = js.block_size as usize;
    let csum = js.csum_v23();
    let tag_bytes = js.tag_bytes();
    let rec_bytes = if js.has(feature::INCOMPAT_64BIT) { 8 } else { 4 };
    let mut txns: Vec<Txn> = Vec::new();
    let mut cur = Txn { seq: js.sequence, ..Default::default() };
    let v1 = !csum && js.feature_compat & feature::COMPAT_CHECKSUM != 0;
    let mut v1_sum = !0u32;
    let mut pos = js.start;
    // Como mucho una vuelta completa al registro.
    let mut budget = js.max_len as u64 + 1;
    loop {
        if budget == 0 {
            return Err("el registro del journal no termina".into());
        }
        budget -= 1;
        let b = log.read(pos)?;
        if be_u32(&b, 0) != MAGIC || be_u32(&b, 8) != cur.seq {
            break;
        }
        match be_u32(&b, 4) {
            block_type::DESCRIPTOR => {
                if csum && !tail_ok(js, &b) {
                    break;
                }
                if v1 {
                    v1_sum = crc32_be(v1_sum, &b);
                }
                let end = bs - if csum { 4 } else { 0 };
                let mut off = 12;
                let mut data_pos = pos;
                let mut last = false;
                while !last && off + tag_bytes <= end {
                    let (block, flags, tag_csum) = if js.has(feature::INCOMPAT_CSUM_V3) {
                        let hi = if js.has(feature::INCOMPAT_64BIT) { be_u32(&b, off + 8) as u64 } else { 0 };
                        (be_u32(&b, off) as u64 | hi << 32, be_u32(&b, off + 4), be_u32(&b, off + 12))
                    } else {
                        let hi = if js.has(feature::INCOMPAT_64BIT) { be_u32(&b, off + 8) as u64 } else { 0 };
                        (be_u32(&b, off) as u64 | hi << 32, be_u16(&b, off + 6) as u32, be_u16(&b, off + 4) as u32)
                    };
                    off += tag_bytes;
                    if flags & tag_flag::SAME_UUID == 0 {
                        off += 16;
                    }
                    last = flags & tag_flag::LAST_TAG != 0;
                    data_pos = log.next(data_pos);
                    if v1 {
                        v1_sum = crc32_be(v1_sum, &log.read(data_pos)?);
                    }
                    cur.blocks.push((block, data_pos, flags, tag_csum));
                }
                pos = data_pos;
            }
            block_type::COMMIT => {
                if csum && !commit_ok(js, &b) {
                    break;
                }
                // Como el kernel: una confirmación con la suma v1 incorrecta termina el registro.
                if v1 && !commit_v1_ok(&b, v1_sum) {
                    break;
                }
                v1_sum = !0;
                cur.committed = true;
                let seq = cur.seq;
                txns.push(std::mem::take(&mut cur));
                cur.seq = seq.wrapping_add(1);
            }
            block_type::REVOKE => {
                if csum && !tail_ok(js, &b) {
                    break;
                }
                let count = (be_u32(&b, 12) as usize).min(bs - if csum { 4 } else { 0 });
                let mut off = 16;
                while off + rec_bytes <= count {
                    let blk = if rec_bytes == 8 {
                        (be_u32(&b, off) as u64) << 32 | be_u32(&b, off + 4) as u64
                    } else {
                        be_u32(&b, off) as u64
                    };
                    cur.revokes.push(blk);
                    off += rec_bytes;
                }
            }
            _ => break,
        }
        pos = log.next(pos);
    }
    out.discarded_uncommitted = !cur.blocks.is_empty() || !cur.revokes.is_empty();
    out.transactions = txns.len() as u32;
    Ok(txns)
}

/// Aplica las transacciones respetando las revocaciones: un bloque registrado en la
/// transacción T no se aplica si alguna transacción ≥ T lo revoca.
fn apply(log: &Log, txns: &[Txn], out: &mut Replay) -> Result<(), String> {
    let js = &log.js;
    let mut revoked: HashMap<u64, u32> = HashMap::new();
    for t in txns {
        for &b in &t.revokes {
            let e = revoked.entry(b).or_insert(t.seq);
            if t.seq.wrapping_sub(*e) as i32 > 0 {
                *e = t.seq;
            }
        }
    }
    let total = log.fs.sb.blocks_count;
    for t in txns {
        for &(block, jpos, flags, tag_csum) in &t.blocks {
            if revoked.get(&block).is_some_and(|r| r.wrapping_sub(t.seq) as i32 >= 0) {
                out.blocks_revoked += 1;
                continue;
            }
            if block >= total {
                return Err(format!("el journal escribe el bloque {block}, fuera del volumen"));
            }
            let mut data = log.read(jpos)?;
            if js.csum_v23() {
                let c = crc32c(crc32c(js.csum_seed(), &t.seq.to_be_bytes()), &data);
                let ok = if js.has(feature::INCOMPAT_CSUM_V3) { c == tag_csum } else { c & 0xFFFF == tag_csum };
                if !ok {
                    out.bad_block_checksums.push(block);
                    continue;
                }
            }
            if flags & tag_flag::ESCAPE != 0 {
                data[..4].copy_from_slice(&MAGIC.to_be_bytes());
            }
            out.blocks.insert(block, data);
            out.blocks_replayed += 1;
        }
    }
    Ok(())
}
