//! Punto único para abrir, analizar y reconstruir un volumen sin saber de antemano
//! su formato. La app, la CLI y el helper solo hablan con [`AnyVolume`] y [`AnyScan`].

use blocksmith_fs_core::{FsError, FsResult, Progress, RebuildPlan, ScanResult, TreeEntry};
use blocksmith_fs_ext4::check::Ext4Scan;
use blocksmith_fs_ext4::Ext4;
use blocksmith_fs_hfsplus::check::HfsScan;
use blocksmith_fs_hfsplus::Volume as HfsVolume;
use blocksmith_io::BlockDevice;

/// Tipos de sistema de archivos que este motor sabe analizar y reconstruir.
pub const SUPPORTED: &[&str] = &["hfsplus", "hfsx", "ext4"];

/// Volumen abierto, del formato que sea.
pub enum AnyVolume<'a> {
    Hfs(Box<HfsVolume<'a>>),
    Ext4(Box<Ext4<'a>>),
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
            Ok(Some(fs)) => Ok(Some(Self::Ext4(Box::new(fs)))),
            Ok(None) => Ok(None),
            Err(e) => Err(FsError::Invalid(format!("ext4: {e}"))),
        }
    }

    pub fn fs_type(&self) -> &'static str {
        match self {
            Self::Hfs(v) if v.vh.is_hfsx() => "hfsx",
            Self::Hfs(_) => "hfsplus",
            Self::Ext4(_) => "ext4",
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
        }
    }

    pub fn scan(&self, progress: &mut dyn Progress) -> FsResult<AnyScan> {
        Ok(match self {
            Self::Hfs(v) => AnyScan::Hfs(Box::new(blocksmith_fs_hfsplus::scan_volume(v, progress)?)),
            Self::Ext4(fs) => AnyScan::Ext4(Box::new(blocksmith_fs_ext4::check::scan_volume(fs, progress)?)),
        })
    }

    /// Plan de reconstrucción a partir de un análisis de este mismo volumen.
    pub fn plan_rebuild(&self, scan: &AnyScan) -> FsResult<RebuildPlan> {
        match (self, scan) {
            (Self::Hfs(v), AnyScan::Hfs(s)) => blocksmith_fs_hfsplus::rebuild::plan_rebuild(v, s),
            (Self::Ext4(fs), AnyScan::Ext4(s)) => blocksmith_fs_ext4::rebuild::plan_rebuild(fs, s),
            _ => Err(FsError::Invalid("el análisis es de otro sistema de archivos".into())),
        }
    }
}

/// Resultado de analizar un [`AnyVolume`].
pub enum AnyScan {
    Hfs(Box<HfsScan>),
    Ext4(Box<Ext4Scan>),
}

impl AnyScan {
    pub fn result(&self) -> &ScanResult {
        match self {
            Self::Hfs(s) => &s.result,
            Self::Ext4(s) => &s.result,
        }
    }

    /// Árbol de directorios tal como está ahora: (id de la raíz, entradas).
    pub fn tree(&self) -> (u64, Vec<TreeEntry>) {
        match self {
            Self::Hfs(s) => (2, s.catalog.entries()),
            Self::Ext4(s) => (blocksmith_fs_ext4::inode::ino::ROOT as u64, s.entries()),
        }
    }

    /// Hay transacciones del journal sin aplicar.
    pub fn journal_pending(&self) -> bool {
        match self {
            Self::Hfs(s) => s.result.findings.iter().any(|f| f.code == "HFS_JOURNAL_PENDING"),
            Self::Ext4(s) => s.journal_pending,
        }
    }
}
