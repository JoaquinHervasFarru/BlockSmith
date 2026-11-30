//! Reproducción del journal: debugfs escribe transacciones reales en el journal
//! (varias, con bloques repetidos, revocaciones, un bloque que empieza por la firma del
//! journal y una transacción final sin confirmar) y el resultado de BlockSmith debe
//! coincidir bloque a bloque con el de `e2fsck -E journal_only`.
#![cfg(unix)]

mod common;

use std::path::Path;
use std::process::Command;

use blocksmith_fs_ext4::jbd2::plan_replay;
use blocksmith_fs_ext4::Ext4;
use blocksmith_io::MemoryDevice;

fn run(cmd: &str, args: &[&str]) -> (bool, String) {
    let o = Command::new(cmd).args(args).output().expect(cmd);
    (o.status.success(), String::from_utf8_lossy(&o.stdout).to_string() + &String::from_utf8_lossy(&o.stderr))
}

/// Contenido de `n` bloques: cada uno distinto y reconocible.
fn data(dir: &Path, name: &str, bs: usize, n: usize, tag: u8, escape_first: bool) -> String {
    let mut v = Vec::new();
    for i in 0..n {
        let mut b = vec![tag.wrapping_add(i as u8); bs];
        b[4..12].copy_from_slice(&(i as u64 * 7919 + tag as u64).to_le_bytes());
        if escape_first && i == 0 {
            b[..4].copy_from_slice(&0xC03B_3998u32.to_be_bytes());
        }
        v.extend(b);
    }
    let p = dir.join(name);
    std::fs::write(&p, v).unwrap();
    p.to_str().unwrap().to_string()
}

#[test]
fn replay_matches_e2fsck() {
    if !common::has("debugfs") || !common::has("e2fsck") || !common::has("mkfs.ext4") {
        eprintln!("sin e2fsprogs: se omite");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    // (nombre, opciones de mkfs, bloque, opciones de jo, bloque lógico del journal que se
    //  estropea, transacciones aplicadas, revocados, bloques con suma incorrecta)
    #[allow(clippy::type_complexity)]
    let variants: &[(&str, &[&str], usize, &str, Option<u64>, u32, u64, usize)] = &[
        ("ext4", &[], 4096, "", None, 5, 1, 0),
        ("ext4-csum3", &[], 4096, "-c", None, 5, 1, 0),
        ("ext4-csum2", &[], 4096, "-c -v 2", None, 5, 1, 0),
        ("ext4-1k-csum3", &["-b", "1024"], 1024, "-c", None, 5, 1, 0),
        ("ext4-32bit", &["-O", "^64bit"], 4096, "-c", None, 5, 1, 0),
        ("ext3", &["-t", "ext3"], 4096, "", None, 5, 1, 0),
        // Sin metadata_csum, «jo -c» activa la suma v1; la de la transacción que solo
        // revoca no cuadra y el registro termina ahí, como en el kernel y en e2fsck.
        ("ext3-csum1", &["-t", "ext3"], 4096, "-c", None, 2, 0, 0),
        // Un bloque de datos estropeado (el de la transacción 2) no se aplica; el resto sí.
        ("ext4-csum3-dato-roto", &[], 4096, "-c", Some(7), 5, 1, 1),
        // La confirmación de la transacción 4 estropeada: se aplican las tres primeras.
        ("ext4-csum3-commit-roto", &[], 4096, "-c", Some(15), 3, 1, 0),
    ];
    for (name, mkfs, bs, jo, corrupt, n_tx, n_rev, n_bad) in variants {
        let img = dir.path().join(format!("{name}.img"));
        std::fs::File::create(&img).unwrap().set_len(32 << 20).unwrap();
        let img_s = img.to_str().unwrap();
        let mut args = vec!["-q", "-F"];
        args.extend_from_slice(mkfs);
        args.push(img_s);
        assert!(run("mkfs.ext4", &args).0, "{name}: mkfs");
        let base = 3000;
        let d = |f: &str, n, tag, esc| data(dir.path(), &format!("{name}-{f}"), *bs, n, tag, esc);
        let script = format!(
            "jo {jo}\n\
             jw -b {a},{b},{c} {d1}\n\
             jw -b {b},{e} {d2}\n\
             jw -r {c}\n\
             jw -b {c},{f} {d3}\n\
             jw -b {g} {d4}\n\
             jw -b {a} -c {d5}\n\
             jc\n",
            a = base,
            b = base + 1,
            c = base + 2,
            e = base + 7,
            f = base + 9,
            g = base + 11,
            d1 = d("d1", 3, 0x10, true),
            d2 = d("d2", 2, 0x40, false),
            d3 = d("d3", 2, 0x70, true),
            d4 = d("d4", 1, 0x90, false),
            d5 = d("d5", 1, 0xB0, false),
        );
        let sp = dir.path().join(format!("{name}.debugfs"));
        std::fs::write(&sp, script).unwrap();
        let (ok, out) = run("debugfs", &["-w", "-f", sp.to_str().unwrap(), img_s]);
        assert!(ok && !out.contains("rror"), "{name}: debugfs\n{out}");
        if let Some(l) = corrupt {
            let (_, out) = run("debugfs", &["-R", &format!("bmap <8> {l}"), img_s]);
            let phys: u64 = out.lines().filter_map(|x| x.trim().parse().ok()).next_back().expect("bmap");
            let mut raw = std::fs::read(&img).unwrap();
            raw[phys as usize * bs + bs / 2] ^= 0xFF;
            std::fs::write(&img, raw).unwrap();
        }
        let logdump = run("debugfs", &["-R", "logdump", img_s]).1;

        // BlockSmith
        let orig = std::fs::read(&img).unwrap();
        let dev = MemoryDevice::new(orig.clone());
        let fs = Ext4::open(&dev).unwrap().unwrap();
        let r = plan_replay(&fs).unwrap().expect("hay journal pendiente");
        let mut ours = orig.clone();
        for (blk, data) in &r.blocks {
            let o = *blk as usize * bs;
            ours[o..o + data.len()].copy_from_slice(data);
        }
        let replayed = MemoryDevice::new(ours.clone());
        let after = Ext4::open(&replayed).unwrap().unwrap();
        assert!(!after.sb.has_incompat(blocksmith_fs_ext4::superblock::incompat::RECOVER));
        if after.sb.metadata_csum() {
            assert_eq!(after.sb.checksum, after.sb.expected_checksum(), "{name}: suma del superbloque");
        }
        assert!(plan_replay(&after).unwrap().is_none(), "{name}: tras reproducir no queda nada pendiente");

        // e2fsck
        let theirs_p = dir.path().join(format!("{name}-e2fsck.img"));
        std::fs::write(&theirs_p, &orig).unwrap();
        let (_, fsck) = run("e2fsck", &["-fy", "-E", "journal_only", theirs_p.to_str().unwrap()]);
        let mut theirs = std::fs::read(&theirs_p).unwrap();
        // e2fsck actualiza la estadística de KB escritos (s_kbytes_written) y con ella la suma
        // del superbloque: se ignoran y la suma nuestra se comprueba aparte.
        for img in [&mut ours, &mut theirs] {
            img[1024 + 0x178..1024 + 0x180].fill(0);
            // Y las horas de escritura y de última comprobación, que pone e2fsck al ejecutarse.
            img[1024 + 0x30..1024 + 0x34].fill(0);
            img[1024 + 0x40..1024 + 0x44].fill(0);
            img[1024 + 0x3FC..1024 + 0x400].fill(0);
        }

        if !r.bad_block_checksums.is_empty() {
            // Con un bloque inválido e2fsck deja la secuencia del journal como estaba; el kernel
            // (y BlockSmith) la adelanta siempre, para que los restos del registro no se puedan
            // tomar después por transacciones nuevas. Se ignoran la secuencia y su suma.
            let (_, out) = run("debugfs", &["-R", "bmap <8> 0", img_s]);
            let j: usize = out.lines().filter_map(|x| x.trim().parse().ok()).next_back().expect("bmap");
            for img in [&mut ours, &mut theirs] {
                img[j * bs + 0x18..j * bs + 0x1C].fill(0);
                img[j * bs + 0xFC..j * bs + 0x100].fill(0);
            }
        }
        let diff: Vec<usize> =
            (0..orig.len() / bs).filter(|i| ours[i * bs..(i + 1) * bs] != theirs[i * bs..(i + 1) * bs]).collect();
        let changed: Vec<usize> =
            (0..orig.len() / bs).filter(|i| orig[i * bs..(i + 1) * bs] != theirs[i * bs..(i + 1) * bs]).collect();
        eprintln!(
            "{name}: {} transacciones, {} bloques, {} revocados; e2fsck cambió {changed:?}; difieren {diff:?}",
            r.transactions, r.blocks_replayed, r.blocks_revoked
        );
        for i in &diff {
            let bytes: Vec<(usize, u8, u8)> = (0..*bs)
                .filter(|j| ours[i * bs + j] != theirs[i * bs + j])
                .map(|j| (j, ours[i * bs + j], theirs[i * bs + j]))
                .collect();
            eprintln!("bloque {i}: {bytes:x?}");
        }
        assert!(diff.is_empty(), "{name}: difieren los bloques {diff:?}\n{fsck}\n{logdump}");
        assert_eq!(
            (r.transactions, r.blocks_revoked, r.bad_block_checksums.len()),
            (*n_tx, *n_rev, *n_bad),
            "{name}\n{logdump}"
        );
        assert!(r.discarded_uncommitted, "{name}: lo que queda tras lo aplicado no se confirma");
    }
}
