//! Punto único para abrir, analizar y reconstruir un volumen sin saber de antemano
//! su formato. La app, la CLI y el helper solo hablan con [`AnyVolume`] y [`AnyScan`].

use blocksmith_fs_core::{FsError, FsResult, Progress, RebuildPlan, ScanResult, TreeEntry};
use blocksmith_fs_ext4::check::Ext4Scan;
use blocksmith_fs_ext4::Ext4;
use blocksmith_fs_hfsplus::check::HfsScan;
use blocksmith_fs_hfsplus::Volume as HfsVolume;
use blocksmith_fs_ntfs::check::NtfsScan;
use blocksmith_fs_ntfs::Ntfs;
use blocksmith_io::BlockDevice;

/// Tipos de sistema de archivos que este motor sabe analizar y reconstruir.
pub const SUPPORTED: &[&str] = &["hfsplus", "hfsx", "ext4", "ntfs"];

/// Volumen abierto, del formato que sea.
pub enum AnyVolume<'a> {
    Hfs(Box<HfsVolume<'a>>),
    Ext4(Box<Ext4<'a>>),
    Ntfs(Box<Ntfs<'a>>),
}

/// Datos de cabecera para listar el volumen sin analizarlo.
#[derive(Debug, Clone)]
pub struct VolumeSummary {
    pub fs_type: &'static str,
    pub name: Option<String>,
    pub block_size: u32,
    pub total_blocks: u64,
    pub free_blocks: u64,
    pub file_count: Option<u32>,
    pub folder_count: Option<u32>,
    pub case_sensitive: bool,
    pub journaled: bool,
}

impl<'a> AnyVolume<'a> {
    /// Abre el volumen que empiece en `dev`. `Ok(None)` si no es de ningún formato
    /// soportado; `Err` si lo es pero la cabecera no permite trabajar con él.
    pub fn open(dev: &'a dyn BlockDevice) -> FsResult<Option<Self>> {
        if let Some(v) = HfsVolume::open(dev)? {
            return Ok(Some(Self::Hfs(Box::new(v))));
        }
        match Ext4::open(dev) {
            Ok(Some(fs)) => return Ok(Some(Self::Ext4(Box::new(fs)))),
            Ok(None) => {}
            Err(e) => return Err(FsError::Invalid(format!("ext4: {e}"))),
        }
        match Ntfs::open(dev) {
            Ok(Some(fs)) => Ok(Some(Self::Ntfs(Box::new(fs)))),
            Ok(None) => Ok(None),
            Err(e) => Err(FsError::Invalid(format!("NTFS: {e}"))),
        }
    }

    pub fn fs_type(&self) -> &'static str {
        match self {
            Self::Hfs(v) if v.vh.is_hfsx() => "hfsx",
            Self::Hfs(_) => "hfsplus",
            Self::Ext4(_) => "ext4",
            Self::Ntfs(_) => "ntfs",
        }
    }

    pub fn summary(&self) -> VolumeSummary {
        match self {
            Self::Hfs(v) => {
                let vh = &v.vh;
                VolumeSummary {
                    fs_type: self.fs_type(),
                    name: blocksmith_fs_hfsplus::volume::volume_name(v),
                    block_size: vh.block_size,
                    total_blocks: vh.total_blocks as u64,
                    free_blocks: vh.free_blocks as u64,
                    file_count: Some(vh.file_count),
                    folder_count: Some(vh.folder_count),
                    case_sensitive: vh.is_hfsx(),
                    journaled: vh.is_journaled(),
                }
            }
            Self::Ext4(fs) => {
                use blocksmith_fs_ext4::superblock::{compat, incompat};
                let sb = &fs.sb;
                VolumeSummary {
                    fs_type: "ext4",
                    name: Some(sb.volume_name.clone()).filter(|n| !n.is_empty()),
                    block_size: sb.block_size,
                    total_blocks: sb.blocks_count,
                    free_blocks: sb.free_blocks,
                    file_count: None,
                    folder_count: None,
                    case_sensitive: !sb.has_incompat(incompat::CASEFOLD),
                    journaled: sb.has_compat(compat::HAS_JOURNAL),
                }
            }
            Self::Ntfs(fs) => {
                let total = fs.boot.total_clusters();
                let free = fs
                    .file(blocksmith_fs_ntfs::mft::sys::BITMAP)
                    .and_then(|b| fs.read_data(&b, ""))
                    .map(|b| {
                        let used: u64 = (0..total)
                            .filter(|c| b.get((c / 8) as usize).is_some_and(|x| x & (1 << (c % 8)) != 0))
                            .count() as u64;
                        total - used
                    })
                    .unwrap_or(0);
                VolumeSummary {
                    fs_type: "ntfs",
                    name: fs.volume_name.clone(),
                    block_size: fs.boot.cluster_size,
                    total_blocks: total,
                    free_blocks: free,
                    file_count: None,
                    folder_count: None,
                    case_sensitive: false,
                    journaled: true,
                }
            }
        }
    }

    pub fn scan(&self, progress: &mut dyn Progress) -> FsResult<AnyScan> {
        Ok(match self {
            Self::Hfs(v) => AnyScan::Hfs(Box::new(blocksmith_fs_hfsplus::scan_volume(v, progress)?)),
            Self::Ext4(fs) => AnyScan::Ext4(Box::new(blocksmith_fs_ext4::check::scan_volume(fs, progress)?)),
            Self::Ntfs(fs) => AnyScan::Ntfs(Box::new(blocksmith_fs_ntfs::check::scan_volume(fs, progress)?)),
        })
    }

    /// Plan de reconstrucción a partir de un análisis de este mismo volumen.
    pub fn plan_rebuild(&self, scan: &AnyScan) -> FsResult<RebuildPlan> {
        match (self, scan) {
            (Self::Hfs(v), AnyScan::Hfs(s)) => blocksmith_fs_hfsplus::rebuild::plan_rebuild(v, s),
            (Self::Ext4(fs), AnyScan::Ext4(s)) => blocksmith_fs_ext4::rebuild::plan_rebuild(fs, s),
            (Self::Ntfs(fs), AnyScan::Ntfs(s)) => blocksmith_fs_ntfs::rebuild::plan_rebuild(fs, s),
            _ => Err(FsError::Invalid("el análisis es de otro sistema de archivos".into())),
        }
    }
}

/// Resultado de analizar un [`AnyVolume`].
pub enum AnyScan {
    Hfs(Box<HfsScan>),
    Ext4(Box<Ext4Scan>),
    Ntfs(Box<NtfsScan>),
}

impl AnyScan {
    pub fn result(&self) -> &ScanResult {
        match self {
            Self::Hfs(s) => &s.result,
            Self::Ext4(s) => &s.result,
            Self::Ntfs(s) => &s.result,
        }
    }

    /// Árbol de directorios tal como está ahora: (id de la raíz, entradas).
    pub fn tree(&self) -> (u64, Vec<TreeEntry>) {
        match self {
            Self::Hfs(s) => (2, s.catalog.entries()),
            Self::Ext4(s) => (blocksmith_fs_ext4::inode::ino::ROOT as u64, s.entries()),
            Self::Ntfs(s) => (blocksmith_fs_ntfs::mft::sys::ROOT, s.entries()),
        }
    }

    /// Hay transacciones del journal sin aplicar.
    pub fn journal_pending(&self) -> bool {
        match self {
            Self::Hfs(s) => s.result.findings.iter().any(|f| f.code == "HFS_JOURNAL_PENDING"),
            Self::Ext4(s) => s.journal_pending,
            Self::Ntfs(s) => s.logfile_pending,
        }
    }
}

// ── Análisis completo (con el journal de ext4 aplicado sobre una copia) ──────

use blocksmith_fs_core::{BlockWrite, DiffChange, DiffEntry, Finding, ObjectType, Severity, WritePhase};
use blocksmith_fs_ext4::jbd2::{plan_replay, Replay};
use blocksmith_io::Overlay;

/// Transacciones del journal aplicadas sobre la copia en memoria.
#[derive(Debug, Clone)]
pub struct JournalReplay {
    pub transactions: u32,
    pub first_transaction: u32,
    pub blocks_replayed: u64,
    pub blocks_revoked: u64,
    pub bad_block_checksums: Vec<u64>,
    pub discarded_uncommitted: bool,
    pub wiped_without_replay: bool,
}

impl From<&Replay> for JournalReplay {
    fn from(r: &Replay) -> Self {
        Self {
            transactions: r.transactions,
            first_transaction: r.first_transaction,
            blocks_replayed: r.blocks_replayed,
            blocks_revoked: r.blocks_revoked,
            bad_block_checksums: r.bad_block_checksums.clone(),
            discarded_uncommitted: r.discarded_uncommitted,
            wiped_without_replay: r.wiped_without_replay,
        }
    }
}

/// Resultado de [`analyze`]: todo con datos propios, sin préstamos del dispositivo.
pub struct Analysis {
    pub summary: VolumeSummary,
    pub result: ScanResult,
    pub root_id: u64,
    pub entries: Vec<TreeEntry>,
    /// El volumen, tal como está en el disco, tiene el journal pendiente.
    pub journal_pending: bool,
    /// Si se ha aplicado el journal sobre la copia, qué se ha aplicado.
    pub journal: Option<JournalReplay>,
    /// Plan de reconstrucción (si se pidió), con el journal incluido.
    pub plan: Option<RebuildPlan>,
}

fn finding(code: &str, severity: Severity, message: String, details: serde_json::Value) -> Finding {
    Finding {
        code: code.into(),
        severity,
        object_type: ObjectType::Header,
        object_id: None,
        node_number: None,
        path: None,
        message,
        details,
    }
}

/// Analiza el volumen que empieza en `dev` y, si se pide, calcula su plan de
/// reconstrucción. Un ext4 con el journal pendiente se analiza con las transacciones
/// confirmadas aplicadas sobre una copia en memoria (nunca sobre el origen), y el plan
/// incluye esas escrituras. `Ok(None)` si no hay un sistema de archivos soportado.
pub fn analyze(dev: &dyn BlockDevice, progress: &mut dyn Progress, with_plan: bool) -> FsResult<Option<Analysis>> {
    let Some(vol) = AnyVolume::open(dev)? else { return Ok(None) };
    let summary = vol.summary();
    let replay = match &vol {
        AnyVolume::Ext4(fs) => {
            progress.phase("Journal");
            Some(plan_replay(fs))
        }
        AnyVolume::Hfs(_) | AnyVolume::Ntfs(_) => None,
    };
    match replay {
        Some(Ok(Some(replay))) => {
            let bs = summary.block_size as u64;
            let overlay = Overlay::new(dev, replay.blocks.iter().map(|(b, d)| (b * bs, d.clone())));
            let fs = Ext4::open(&overlay)
                .map_err(|e| FsError::Invalid(format!("ext4 con el journal aplicado: {e}")))?
                .ok_or_else(|| FsError::Invalid("el journal aplicado deja el superbloque ilegible".into()))?;
            let applied = AnyVolume::Ext4(Box::new(fs));
            let scan = applied.scan(progress)?;
            let plan = if with_plan {
                progress.phase("Plan de reconstrucción");
                let mut plan = applied.plan_rebuild(&scan)?;
                merge_replay(&replay, bs, &mut plan);
                Some(plan)
            } else {
                None
            };
            let (root_id, entries) = scan.tree();
            let mut result = scan.result().clone();
            let info = JournalReplay::from(&replay);
            result.findings.retain(|f| f.code != "EXT4_JOURNAL_PENDING");
            result.findings.insert(0, replay_finding(&info));
            if !info.bad_block_checksums.is_empty() {
                result.findings.insert(
                    1,
                    finding(
                        "EXT4_JOURNAL_BLOCK_CHECKSUM",
                        Severity::Critical,
                        format!(
                            "{} bloques del journal tienen la suma de control incorrecta y no se aplican; su contenido \
                             en el volumen puede estar desfasado",
                            info.bad_block_checksums.len()
                        ),
                        serde_json::json!({ "blocks": info.bad_block_checksums }),
                    ),
                );
            }
            Ok(Some(Analysis { summary, result, root_id, entries, journal_pending: true, journal: Some(info), plan }))
        }
        other => {
            let scan = vol.scan(progress)?;
            let journal_pending = scan.journal_pending();
            let mut result = scan.result().clone();
            if let Some(Err(why)) = &other {
                if let Some(f) = result.findings.iter_mut().find(|f| f.code == "EXT4_JOURNAL_PENDING") {
                    f.severity = Severity::Critical;
                    f.message = format!("{}. No se puede aplicar: {why}", f.message);
                }
            }
            let plan = if with_plan {
                progress.phase("Plan de reconstrucción");
                Some(vol.plan_rebuild(&scan)?)
            } else {
                None
            };
            let (root_id, entries) = scan.tree();
            Ok(Some(Analysis { summary, result, root_id, entries, journal_pending, journal: None, plan }))
        }
    }
}

/// «1 transacción», «3 transacciones».
fn transactions(n: u32) -> String {
    if n == 1 {
        "1 transacción".into()
    } else {
        format!("{n} transacciones")
    }
}

fn replay_finding(j: &JournalReplay) -> Finding {
    let message = if j.wiped_without_replay {
        "El journal tenía datos sin la marca de recuperación: se descartan, como al montar el volumen".to_string()
    } else if j.transactions == 0 {
        "El volumen está marcado con el journal pendiente, pero el journal está vacío: solo hay que quitar la marca"
            .to_string()
    } else {
        format!(
            "El journal tiene {} sin aplicar (el volumen no se desmontó limpiamente). El análisis la{} tiene en \
             cuenta, aplicada{} sobre una copia en memoria, y la reconstrucción la{} escribe",
            transactions(j.transactions),
            if j.transactions == 1 { "" } else { "s" },
            if j.transactions == 1 { "" } else { "s" },
            if j.transactions == 1 { "" } else { "s" }
        )
    };
    finding(
        "EXT4_JOURNAL_PENDING",
        Severity::Minor,
        message,
        serde_json::json!({
            "transactions": j.transactions,
            "first_transaction": j.first_transaction,
            "blocks": j.blocks_replayed,
            "revoked": j.blocks_revoked,
            "discarded_uncommitted": j.discarded_uncommitted,
        }),
    )
}

/// Añade al principio del plan todas las escrituras de la reproducción del journal, en
/// orden seguro (los superbloques del journal y del volumen, los últimos), aunque el plan
/// vuelva a escribir después alguno de esos bloques: así el contenido del journal viejo
/// queda en su sitio antes de que nada pueda sobrescribir su registro, y un corte en
/// cualquier punto deja o el journal aún pendiente o su resultado ya aplicado.
fn merge_replay(replay: &Replay, bs: u64, plan: &mut RebuildPlan) {
    let mut bytes = 0u64;
    let new: Vec<BlockWrite> = replay
        .ordered()
        .map(|(blk, d)| {
            bytes += d.len() as u64;
            BlockWrite {
                offset: blk * bs,
                data: d.clone(),
                phase: WritePhase::Data,
                label: format!("journal: bloque {blk}"),
            }
        })
        .collect();
    plan.writes.splice(0..0, new);
    let j = JournalReplay::from(replay);
    let note = if j.wiped_without_replay {
        "Journal vaciado sin aplicar sus datos (no estaba marcado como pendiente)".to_string()
    } else {
        format!(
            "{} del journal ({} bloques, {} revocados){}",
            transactions(j.transactions),
            j.blocks_replayed,
            j.blocks_revoked,
            if j.discarded_uncommitted { "; la última, sin confirmar, se descarta" } else { "" }
        )
    };
    plan.diff.insert(
        0,
        DiffEntry {
            object_id: blocksmith_fs_ext4::inode::ino::JOURNAL as u64,
            change: DiffChange::JournalReplayed,
            old_path: Some("(journal)".into()),
            new_path: Some("(journal)".into()),
            is_folder: false,
            size_bytes: bytes,
            note: Some(note),
        },
    );
}

/// Copia el contenido del volumen a `dest` sin escribir en él (de momento, NTFS).
pub fn recover(
    dev: &dyn BlockDevice,
    dest: &std::path::Path,
    progress: &mut dyn Progress,
) -> FsResult<blocksmith_fs_core::RecoverResult> {
    match AnyVolume::open(dev)? {
        Some(AnyVolume::Ntfs(fs)) => {
            let scan = blocksmith_fs_ntfs::check::scan_volume(&fs, progress)?;
            progress.phase("Copiando archivos");
            blocksmith_fs_ntfs::recover::recover(&fs, &scan, dest, progress)
        }
        Some(_) => Err(FsError::Unsupported("la recuperación de archivos aún solo está disponible para NTFS")),
        None => Err(FsError::Invalid("no hay un sistema de archivos reconocible".into())),
    }
}
