//! Daños hechos a mano sobre una imagen NTFS en memoria.
#![allow(dead_code)]

use blocksmith_fs_ntfs::attributes::{kind, Body};
use blocksmith_fs_ntfs::index_i30::{parse_block, parse_root};
use blocksmith_fs_ntfs::mft::{apply_fixups, protect, reference, sys};
use blocksmith_fs_ntfs::runlist::{decode, encode, Run};
use blocksmith_fs_ntfs::Ntfs;
use blocksmith_io::MemoryDevice;

/// Número de registro de una ruta («/a/b»).
pub fn lookup(img: &[u8], path: &str) -> u64 {
    let dev = MemoryDevice::new(img.to_vec());
    let fs = Ntfs::open(&dev).unwrap().unwrap();
    let mut cur = sys::ROOT;
    for part in path.split('/').filter(|p| !p.is_empty()) {
        let f = fs.file(cur).unwrap();
        let e = fs.read_dir(&f).entries.into_iter().find(|e| e.name.name == part).unwrap_or_else(|| panic!("{path}"));
        cur = reference(e.reference).0;
    }
    cur
}

fn with_fs<T>(img: &[u8], f: impl FnOnce(&Ntfs) -> T) -> T {
    let dev = MemoryDevice::new(img.to_vec());
    let fs = Ntfs::open(&dev).unwrap().unwrap();
    f(&fs)
}

/// Modifica un registro como lo haría NTFS: sin fixups, cambia y vuelve a protegerlo.
pub fn patch_record(img: &mut [u8], n: u64, change: impl FnOnce(&mut Vec<u8>)) {
    let (off, rs) = with_fs(img, |fs| (fs.record_offset(n).unwrap() as usize, fs.record_size() as usize));
    let mut b = img[off..off + rs].to_vec();
    apply_fixups(&mut b).unwrap();
    change(&mut b);
    protect(&mut b).unwrap();
    img[off..off + rs].copy_from_slice(&b);
}

/// Bytes crudos del registro (para dañarlos sin proteger).
pub fn record_range(img: &[u8], n: u64) -> std::ops::Range<usize> {
    with_fs(img, |fs| {
        let off = fs.record_offset(n).unwrap() as usize;
        off..off + fs.record_size() as usize
    })
}

/// Offset en la imagen del byte `pos` del atributo no residente (tipo, nombre) del registro `n`.
pub fn attr_byte_offset(img: &[u8], n: u64, k: u32, name: &str, pos: u64) -> usize {
    with_fs(img, |fs| {
        let f = fs.file(n).unwrap();
        let runs = blocksmith_fs_ntfs::volume::runs_of(&f.attrs(k, name));
        let cs = fs.cluster_size();
        let vcn = pos / cs;
        let r = runs.iter().find(|r| vcn >= r.vcn && vcn < r.vcn + r.len).unwrap();
        ((r.lcn.unwrap() + vcn - r.vcn) * cs + pos % cs) as usize
    })
}

/// Cambia un bit de $Bitmap (clústeres).
pub fn flip_cluster_bit(img: &mut [u8], cluster: u64) {
    let o = attr_byte_offset(img, sys::BITMAP, kind::DATA, "", cluster / 8);
    img[o] ^= 1 << (cluster % 8);
}

/// Cambia un bit del mapa de bits de la MFT.
pub fn flip_record_bit(img: &mut [u8], record: u64) {
    let o = attr_byte_offset(img, sys::MFT, kind::BITMAP, "", record / 8);
    img[o] ^= 1 << (record % 8);
}

/// Primer clúster del $DATA de un archivo no residente.
pub fn first_cluster(img: &[u8], n: u64) -> u64 {
    with_fs(img, |fs| {
        let f = fs.file(n).unwrap();
        blocksmith_fs_ntfs::volume::runs_of(&f.attrs(kind::DATA, "")).iter().find_map(|r| r.lcn).unwrap()
    })
}

/// Un clúster libre según $Bitmap (lejos del principio).
pub fn free_cluster(img: &[u8]) -> u64 {
    with_fs(img, |fs| {
        let b = fs.read_data(&fs.file(sys::BITMAP).unwrap(), "").unwrap();
        let total = fs.boot.total_clusters();
        (total / 2..total).find(|c| b[(*c / 8) as usize] & (1 << (c % 8)) == 0).unwrap()
    })
}

/// Offset dentro del registro (sin fixups) del valor del primer atributo de ese tipo.
pub fn resident_value_offset(rec: &[u8], k: u32) -> usize {
    let mut p = u16::from_le_bytes([rec[0x14], rec[0x15]]) as usize;
    loop {
        let t = u32::from_le_bytes(rec[p..p + 4].try_into().unwrap());
        assert_ne!(t, kind::END, "sin atributo {k:#x}");
        let len = u32::from_le_bytes(rec[p + 4..p + 8].try_into().unwrap()) as usize;
        if t == k {
            return p + u16::from_le_bytes([rec[p + 0x14], rec[p + 0x15]]) as usize;
        }
        p += len;
    }
}

/// Hace que el $DATA (de un solo tramo) del registro `b` use los clústeres de `a`.
pub fn share_clusters(img: &mut [u8], a: u64, b: u64) {
    let lcn = first_cluster(img, a);
    patch_record(img, b, |rec| {
        let mut p = u16::from_le_bytes([rec[0x14], rec[0x15]]) as usize;
        loop {
            let t = u32::from_le_bytes(rec[p..p + 4].try_into().unwrap());
            let len = u32::from_le_bytes(rec[p + 4..p + 8].try_into().unwrap()) as usize;
            if t == kind::DATA && rec[p + 8] == 1 {
                let mp = p + u16::from_le_bytes([rec[p + 0x20], rec[p + 0x21]]) as usize;
                let runs = decode(&rec[mp..p + len], 0).unwrap();
                let new = encode(&[Run { vcn: 0, lcn: Some(lcn), len: runs[0].len }]);
                assert!(new.len() <= p + len - mp, "la runlist nueva no cabe");
                rec[mp..p + len].fill(0);
                rec[mp..mp + new.len()].copy_from_slice(&new);
                return;
            }
            p += len;
        }
    });
}

/// Cambia el primer carácter del nombre de una entrada del primer bloque de índice de
/// la carpeta `d` (así queda desordenada y sin coincidir con su registro).
pub fn scramble_index_entry(img: &mut [u8], d: u64, which: usize) {
    let (off, bs) = with_fs(img, |fs| {
        let f = fs.file(d).unwrap();
        let root = parse_root(f.attrs(kind::INDEX_ROOT, "$I30")[0].value().unwrap()).unwrap();
        let alloc = f.attrs(kind::INDEX_ALLOCATION, "$I30");
        assert!(!alloc.is_empty(), "la carpeta {d} no tiene bloques de índice");
        let Body::NonResident { runs, .. } = &alloc[0].body else { unreachable!() };
        ((runs[0].lcn.unwrap() * fs.cluster_size()) as usize, root.block_size as usize)
    });
    let mut b = img[off..off + bs].to_vec();
    apply_fixups(&mut b).unwrap();
    let (_, node) = parse_block(&b).unwrap();
    let e = &node.entries[which];
    let name_at = e.offset + 16 + 0x42;
    b[name_at..name_at + 2].copy_from_slice(&(b'z' as u16).to_le_bytes());
    protect(&mut b).unwrap();
    img[off..off + bs].copy_from_slice(&b);
}

/// (descripción, código esperado, ¿destruye datos por sí mismo?, cómo se aplica)
pub type Damage = (&'static str, &'static str, bool, Box<dyn Fn(&mut Vec<u8>)>);

pub fn damages() -> Vec<Damage> {
    vec![
        (
            "enlaces",
            "NTFS_LINK_COUNT",
            false,
            Box::new(|img| {
                let n = lookup(img, "/corto.txt");
                patch_record(img, n, |r| r[0x12..0x14].copy_from_slice(&5u16.to_le_bytes()));
            }),
        ),
        (
            "registro sin firma",
            "NTFS_RECORD_DAMAGED",
            true,
            Box::new(|img| {
                let n = lookup(img, "/carpeta/a/b/c/profundo.txt");
                let r = record_range(img, n);
                img[r.start..r.start + 4].copy_from_slice(b"XXXX");
            }),
        ),
        (
            "escritura partida",
            "NTFS_RECORD_DAMAGED",
            true,
            Box::new(|img| {
                let n = lookup(img, "/vacio.txt");
                let r = record_range(img, n);
                img[r.start + 1022] ^= 0xFF;
            }),
        ),
        (
            "clúster en uso marcado libre",
            "NTFS_BITMAP_UNDERALLOC",
            false,
            Box::new(|img| {
                let c = first_cluster(img, lookup(img, "/grande.bin"));
                flip_cluster_bit(img, c);
            }),
        ),
        (
            "clúster libre marcado en uso",
            "NTFS_BITMAP_LEAK",
            false,
            Box::new(|img| {
                let c = free_cluster(img);
                flip_cluster_bit(img, c);
            }),
        ),
        (
            "registro en uso marcado libre",
            "NTFS_MFT_BITMAP_UNDERALLOC",
            false,
            Box::new(|img| {
                let n = lookup(img, "/corto.txt");
                flip_record_bit(img, n);
            }),
        ),
        (
            "padre cambiado",
            "NTFS_NOT_IN_INDEX",
            false,
            Box::new(|img| {
                let n = lookup(img, "/carpeta/a/b/c/profundo.txt");
                patch_record(img, n, |r| {
                    let v = resident_value_offset(r, kind::FILE_NAME);
                    r[v..v + 8].copy_from_slice(&(5u64 | 5u64 << 48).to_le_bytes());
                });
            }),
        ),
        (
            "padre no válido",
            "NTFS_PARENT_INVALID",
            false,
            Box::new(|img| {
                let n = lookup(img, "/carpeta/a/b/c/profundo.txt");
                let not_dir = lookup(img, "/corto.txt");
                patch_record(img, n, |r| {
                    let v = resident_value_offset(r, kind::FILE_NAME);
                    r[v..v + 8].copy_from_slice(&not_dir.to_le_bytes());
                });
            }),
        ),
        (
            "secuencia cambiada",
            "NTFS_INDEX_STALE",
            false,
            Box::new(|img| {
                let n = lookup(img, "/corto.txt");
                patch_record(img, n, |r| {
                    let s = u16::from_le_bytes([r[0x10], r[0x11]]).wrapping_add(7);
                    r[0x10..0x12].copy_from_slice(&s.to_le_bytes());
                });
            }),
        ),
        (
            "clústeres compartidos",
            "NTFS_CLUSTER_DUPLICATE",
            true,
            Box::new(|img| {
                let (a, b) = (lookup(img, "/relleno/r00001"), lookup(img, "/relleno/r00003"));
                share_clusters(img, a, b);
            }),
        ),
        (
            "índice desordenado",
            "NTFS_INDEX_ORDER",
            false,
            Box::new(|img| {
                let d = lookup(img, "/muchos");
                scramble_index_entry(img, d, 3);
            }),
        ),
        (
            "$MFTMirr distinto",
            "NTFS_MFTMIRR",
            false,
            Box::new(|img| {
                let o = attr_byte_offset(img, 1, kind::DATA, "", 0x200);
                img[o] ^= 0x01;
            }),
        ),
        (
            "copia del arranque distinta",
            "NTFS_BOOT_BACKUP",
            false,
            Box::new(|img| {
                let n = img.len();
                img[n - 512 + 0x48] ^= 0xFF;
            }),
        ),
        (
            "volumen sucio",
            "NTFS_VOLUME_DIRTY",
            false,
            Box::new(|img| {
                patch_record(img, 3, |r| {
                    let v = resident_value_offset(r, kind::VOLUME_INFORMATION);
                    r[v + 0x0A] |= 0x01;
                });
            }),
        ),
    ]
}
