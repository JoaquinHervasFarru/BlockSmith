//! Recuperación: de volúmenes dañados se copian todos los contenidos a otra carpeta
//! (también los que el índice perdió y los huérfanos) sin tocar la imagen.
#![cfg(unix)]

mod common;

use blocksmith_fs_core::Progress;
use blocksmith_fs_ntfs::check::scan_volume;
use blocksmith_fs_ntfs::recover::recover;
use blocksmith_fs_ntfs::Ntfs;
use blocksmith_io::{BlockDevice, MemoryDevice};
use common::damage::damages;
use common::*;

struct Quiet;
impl Progress for Quiet {
    fn phase(&mut self, _: &str) {}
    fn advance(&mut self, _: u64, _: u64) {}
    fn is_cancelled(&self) -> bool {
        false
    }
}

fn files_under(dir: &std::path::Path) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                stack.push(p);
            } else {
                let c = std::fs::read(&p).unwrap();
                if !c.starts_with(b"IntxLNK\x01") {
                    out.push(c);
                }
            }
        }
    }
    out.sort();
    out
}

#[test]
fn files_are_copied_out_of_damaged_volumes() {
    if !can_mount() {
        eprintln!("sin ntfs-3g/FUSE o sin root: se omite");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let img = dir.path().join("base.img");
    mkntfs(&img, 48, &[]);
    let want = {
        let m = mount(&img, &dir.path().join("m"));
        populate(&m.dir, 4096)
    };
    let mut expected: Vec<Vec<u8>> = want.values().flatten().cloned().collect();
    expected.sort();
    let base = std::fs::read(&img).unwrap();
    for (what, _, lossy, apply) in &damages() {
        let mut damaged = base.clone();
        apply(&mut damaged);
        let dev = MemoryDevice::new(damaged.clone());
        let fs = Ntfs::open(&dev).unwrap().unwrap();
        let scan = scan_volume(&fs, &mut Quiet).unwrap();
        let out = dir.path().join(format!("rec-{}", what.replace(' ', "-")));
        let r = recover(&fs, &scan, &out, &mut Quiet).unwrap();
        assert_eq!(dev.read_vec(0, damaged.len()).unwrap(), damaged, "{what}: la imagen no se toca");
        let got = files_under(&out);
        let missing = expected.iter().filter(|c| !got.contains(c)).count();
        if *lossy {
            assert!(missing <= 2, "{what}: faltan {missing}");
        } else {
            assert_eq!(missing, 0, "{what}: faltan {missing} contenidos; fallos: {:?}", r.failed);
            assert!(r.failed.is_empty(), "{what}: {:?}", r.failed);
        }
        if *what == "padre no válido" {
            assert!(out.join("found.000/profundo.txt").exists(), "el huérfano va a found.000");
        }
        eprintln!("{what}: {} archivos, {} bytes", r.files_copied, r.bytes_copied);
    }
}
