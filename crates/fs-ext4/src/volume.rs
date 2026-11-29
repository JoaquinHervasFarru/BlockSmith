//! Apertura de un volumen ext2/3/4 y lectura de inodos, archivos y directorios.

use blocksmith_io::BlockDevice;

use crate::dir::{parse_block, DirBlockError, DirEntry};
use crate::extents::{extent_map, indirect_map, BlockSource, FileMap, Run};
use crate::groups::GroupDesc;
use crate::inode::{flags, Inode};
use crate::superblock::{incompat, Superblock, OFFSET, SIZE};

pub struct Ext4<'a> {
    pub dev: &'a dyn BlockDevice,
    pub sb: Superblock,
    pub groups: Vec<GroupDesc>,
    /// Bloques donde están los descriptores de grupo (copia primaria).
    pub gdt_blocks: Vec<u64>,
}

impl BlockSource for Ext4<'_> {
    fn block_size(&self) -> usize {
        self.sb.block_size as usize
    }
    fn total_blocks(&self) -> u64 {
        self.sb.blocks_count
    }
    fn read_block(&self, n: u64) -> Option<Vec<u8>> {
        self.block(n).ok()
    }
}

/// Directorio leído: entradas y problemas de cada bloque.
#[derive(Debug, Default, Clone)]
pub struct DirRead {
    pub entries: Vec<DirEntry>,
    pub errors: Vec<(u64, DirBlockError)>,
    /// Bloques lógicos con la suma de la cola incorrecta.
    pub bad_csum: Vec<u64>,
}

impl<'a> Ext4<'a> {
    /// Abre el volumen si el dispositivo empieza por un superbloque ext2/3/4.
    pub fn open(dev: &'a dyn BlockDevice) -> Result<Option<Self>, String> {
        if dev.len() < OFFSET + SIZE as u64 {
            return Ok(None);
        }
        let raw = dev.read_vec(OFFSET, SIZE).map_err(|e| e.to_string())?;
        let Some(sb) = Superblock::parse(&raw) else { return Ok(None) };
        if sb.blocks_per_group == 0 || sb.inodes_per_group == 0 || sb.inode_size < 128 {
            return Err("superbloque con geometría imposible".into());
        }
        let unknown = sb.feature_incompat & !incompat::SUPPORTED;
        if unknown != 0 {
            return Err(format!("funciones incompatibles desconocidas ({unknown:#x})"));
        }
        let bs = sb.block_size as u64;
        let groups_n = sb.group_count() as usize;
        let ds = sb.desc_size as usize;
        let per_block = (bs as usize / ds) as u64;
        let gdt_count = (groups_n as u64).div_ceil(per_block);
        let first = sb.first_data_block as u64 + 1;
        let mut gdt_blocks = Vec::new();
        for i in 0..gdt_count {
            let b = if sb.has_incompat(incompat::META_BG) && i >= sb.first_meta_bg as u64 {
                // meta_bg: cada bloque de descriptores vive en el primer grupo de su grupo meta.
                let g = (i * per_block) as u32;
                sb.first_data_block as u64 + g as u64 * sb.blocks_per_group as u64 + sb.group_has_super(g) as u64
            } else {
                first + i
            };
            gdt_blocks.push(b);
        }
        let mut groups = Vec::with_capacity(groups_n);
        for (i, b) in gdt_blocks.iter().enumerate() {
            let data = dev.read_vec(b * bs, bs as usize).map_err(|e| e.to_string())?;
            for j in 0..per_block as usize {
                if i * per_block as usize + j >= groups_n {
                    break;
                }
                groups.push(GroupDesc::parse(&data[j * ds..(j + 1) * ds], ds));
            }
        }
        Ok(Some(Self { dev, sb, groups, gdt_blocks }))
    }

    pub fn block_size(&self) -> u64 {
        self.sb.block_size as u64
    }

    pub fn block(&self, n: u64) -> Result<Vec<u8>, String> {
        if n >= self.sb.blocks_count {
            return Err(format!("bloque {n} fuera del volumen"));
        }
        self.dev.read_vec(n * self.block_size(), self.block_size() as usize).map_err(|e| e.to_string())
    }

    /// Offset en bytes del inodo `ino` (empezando en 1).
    pub fn inode_offset(&self, ino: u32) -> Option<u64> {
        if ino == 0 || ino > self.sb.inodes_count {
            return None;
        }
        let g = ((ino - 1) / self.sb.inodes_per_group) as usize;
        let idx = ((ino - 1) % self.sb.inodes_per_group) as u64;
        let table = self.groups.get(g)?.inode_table;
        Some(table * self.block_size() + idx * self.sb.inode_size as u64)
    }

    pub fn inode(&self, ino: u32) -> Result<Inode, String> {
        let off = self.inode_offset(ino).ok_or_else(|| format!("inodo {ino} fuera de rango"))?;
        let raw = self.dev.read_vec(off, self.sb.inode_size as usize).map_err(|e| e.to_string())?;
        Ok(Inode::parse(ino, &raw))
    }

    pub fn csum_seed(&self) -> Option<u32> {
        self.sb.metadata_csum().then(|| self.sb.csum_seed())
    }

    /// Mapa de bloques del archivo (vacío si no tiene bloques de datos propios).
    pub fn file_map(&self, ino: &Inode) -> FileMap {
        if !ino.has_data_blocks() {
            return FileMap::default();
        }
        if ino.has_flag(flags::EXTENTS) {
            extent_map(self, &ino.block, self.csum_seed().map(|s| ino.csum_seed(s)))
        } else {
            indirect_map(self, &ino.block)
        }
    }

    /// Contenido completo de un archivo (con los huecos a cero).
    pub fn read_file(&self, ino: &Inode) -> Result<Vec<u8>, String> {
        if ino.has_flag(flags::INLINE_DATA) {
            return Ok(ino.inline_data());
        }
        if ino.is_fast_symlink() {
            return Ok(ino.block[..ino.size as usize].to_vec());
        }
        let map = self.file_map(ino);
        let bs = self.block_size();
        let mut out = vec![0u8; ino.size as usize];
        for Run { logical, physical, len, uninit } in &map.runs {
            if *uninit {
                continue;
            }
            for k in 0..*len as u64 {
                let off = (logical + k) * bs;
                if off >= ino.size {
                    break;
                }
                let data = self.block(physical + k)?;
                let n = (ino.size - off).min(bs) as usize;
                out[off as usize..off as usize + n].copy_from_slice(&data[..n]);
            }
        }
        Ok(out)
    }

    /// Entradas de un directorio, recorriendo todos sus bloques (los nodos del índice
    /// htree aparecen como entradas vacías y se saltan solos).
    pub fn read_dir(&self, ino: &Inode) -> DirRead {
        let mut out = DirRead::default();
        let csum = self.sb.metadata_csum();
        let seed = self.csum_seed().map(|s| ino.csum_seed(s));
        if ino.has_flag(flags::INLINE_DATA) {
            // Directorio en línea: 4 bytes con el inodo padre y entradas a continuación.
            let data = ino.inline_data();
            if data.len() >= 4 {
                let parent = u32::from_le_bytes(data[..4].try_into().expect("4 bytes"));
                out.entries.push(DirEntry {
                    inode: ino.number,
                    name: b".".to_vec(),
                    file_type: 2,
                    block: 0,
                    offset: 0,
                    rec_len: 0,
                });
                out.entries.push(DirEntry {
                    inode: parent,
                    name: b"..".to_vec(),
                    file_type: 2,
                    block: 0,
                    offset: 0,
                    rec_len: 0,
                });
                let (e, err) = parse_block(&data[4..], 0, false);
                out.entries.extend(e);
                if let Some(err) = err {
                    out.errors.push((0, err));
                }
            }
            return out;
        }
        let map = self.file_map(ino);
        for run in &map.runs {
            for k in 0..run.len as u64 {
                let logical = run.logical + k;
                let Ok(b) = self.block(run.physical + k) else { continue };
                if csum && crate::dir::has_tail(&b) {
                    if let Some(seed) = seed {
                        if crate::checksum::crc32c(seed, &b[..b.len() - crate::dir::TAIL])
                            != crate::dir::tail_checksum(&b)
                        {
                            out.bad_csum.push(logical);
                        }
                    }
                }
                let (e, err) = parse_block(&b, logical, csum);
                out.entries.extend(e);
                if let Some(err) = err {
                    out.errors.push((logical, err));
                }
            }
        }
        out
    }
}
