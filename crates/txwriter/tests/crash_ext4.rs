//! Cortes durante la escritura directa de una reconstrucción ext4 (volúmenes creados por
//! mkfs.ext4 y dañados con debugfs). ext4 se repara en su sitio (inodos y bloques de
//! directorio), así que un corte puede dejar el volumen a medias hasta que se revierta o
//! se complete; lo que se exige en cada corte posible, limpio o a medias, es que
//! - revertir devuelva exactamente el original,
//! - completar dé exactamente el mismo resultado que la escritura sin cortes,
//! - y ese resultado lo den por sano BlockSmith y e2fsck.
#![cfg(unix)]

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

use blocksmith_fs_core::{Progress, Severity, WritePhase};
use blocksmith_fs_ext4::check::scan_volume;
use blocksmith_fs_ext4::rebuild::plan_rebuild;
use blocksmith_fs_ext4::Ext4;
use blocksmith_io::MemoryDevice;
use blocksmith_txwriter::{
    apply, prepare, roll_forward, rollback, Control, MemTarget, Observer, PlannedWrite, TxError, TxMeta,
};

struct Quiet;
impl Progress for Quiet {
    fn phase(&mut self, _: &str) {}
    fn advance(&mut self, _: u64, _: u64) {}
    fn is_cancelled(&self) -> bool {
        false
    }
}

struct CrashAt(u32, Control);
impl Observer for CrashAt {
    fn before_write(&mut self, seq: u32, _: WritePhase) -> Control {
        if seq == self.0 {
            self.1
        } else {
            Control::Continue
        }
    }
}

fn ok(cmd: &str, args: &[&str]) -> bool {
    Command::new(cmd).args(args).output().map(|o| o.status.success()).unwrap_or(false)
}

/// Códigos no cosméticos que ve BlockSmith (`None` si ya no se reconoce como ext4).
fn codes(img: &[u8]) -> Option<BTreeSet<String>> {
    let dev = MemoryDevice::new(img.to_vec());
    let fs = Ext4::open(&dev).ok()??;
    let s = scan_volume(&fs, &mut Quiet).ok()?;
    Some(s.result.findings.iter().filter(|f| f.severity != Severity::Cosmetic).map(|f| f.code.clone()).collect())
}

fn e2fsck_clean(dir: &Path, img: &[u8]) -> bool {
    let p = dir.join("check.img");
    std::fs::write(&p, img).unwrap();
    ok("e2fsck", &["-fn", p.to_str().unwrap()])
}

/// Volumen de 8 MB con contenido y el daño indicado (órdenes de debugfs).
fn volume(dir: &Path, name: &str, mkfs: &[&str], damage: &str) -> Vec<u8> {
    let src = dir.join(format!("{name}-src"));
    for d in ["a/b/c", "d", "e"] {
        std::fs::create_dir_all(src.join(d)).unwrap();
    }
    for i in 0..12 {
        std::fs::write(src.join(format!("a/f{i}.txt")), format!("archivo {i}\n").repeat(i * 300 + 1)).unwrap();
    }
    std::fs::write(src.join("a/b/c/grande.bin"), vec![0x5au8; 200_000]).unwrap();
    std::fs::write(src.join("d/x"), "x").unwrap();
    let img = dir.join(format!("{name}.img"));
    std::fs::File::create(&img).unwrap().set_len(8 << 20).unwrap();
    let mut args = vec!["-q", "-F"];
    args.extend_from_slice(mkfs);
    let (s, i) = (src.to_str().unwrap().to_string(), img.to_str().unwrap().to_string());
    args.extend_from_slice(&["-d", &s, &i]);
    assert!(ok("mkfs.ext4", &args), "mkfs.ext4 {args:?}");
    let script = dir.join(format!("{name}.debugfs"));
    std::fs::write(&script, damage).unwrap();
    assert!(ok("debugfs", &["-w", "-f", script.to_str().unwrap(), &i]));
    std::fs::read(&img).unwrap()
}

#[test]
fn interruption_at_every_write_is_recoverable() {
    if !ok("mkfs.ext4", &["-V"]) || !ok("debugfs", &["-V"]) || !ok("e2fsck", &["-V"]) {
        eprintln!("sin e2fsprogs: se omite");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let cases: [(&str, &[&str], &str); 3] = [
        ("desconectada", &[], "unlink /a/b\nsif /d/x links_count 7\n"),
        ("bloques compartidos", &[], "sif /a/f3.txt block[2] 0\nsif /e mode 0100644\n"),
        ("ext3", &["-t", "ext3", "-O", "^metadata_csum"], "unlink /a/b\nfreeb 300 20\n"),
    ];
    let (mut checked, mut worse) = (0, 0);
    for (name, mkfs, damage) in cases {
        let orig = volume(dir.path(), name, mkfs, damage);
        let orig_codes = codes(&orig).expect("ext4");
        assert!(!orig_codes.is_empty(), "{name}: el daño no se detecta");
        let dev = MemoryDevice::new(orig.clone());
        let fs = Ext4::open(&dev).unwrap().unwrap();
        let plan = plan_rebuild(&fs, &scan_volume(&fs, &mut Quiet).unwrap()).unwrap();
        let writes: Vec<PlannedWrite> = plan
            .ordered_writes()
            .map(|w| PlannedWrite { offset: w.offset, data: w.data.clone(), phase: w.phase, label: w.label.clone() })
            .collect();
        let meta = TxMeta {
            target: name.into(),
            target_len: orig.len() as u64,
            base_offset: 0,
            volume_len: orig.len() as u64,
            created_at: String::new(),
            plan_sha256: String::new(),
            label: name.into(),
            first_commit: None,
        };

        let mut full = MemTarget(orig.clone());
        let mut tx = prepare(&full, writes.clone(), &dir.path().join(format!("{name}-full")), meta.clone()).unwrap();
        apply(&mut tx, &mut full, &mut ()).unwrap();
        assert_eq!(codes(&full.0), Some(BTreeSet::new()), "{name}: el resultado completo no está sano");
        assert!(e2fsck_clean(dir.path(), &full.0), "{name}: e2fsck rechaza el resultado completo");

        for seq in 0..writes.len() as u32 {
            for mode in [Control::Crash, Control::Torn] {
                let what = format!("{name}: corte {mode:?} en la escritura {seq} ({})", writes[seq as usize].label);
                let undo = dir.path().join(format!("{name}-{seq}-{mode:?}"));
                let mut t = MemTarget(orig.clone());
                let mut tx = prepare(&t, writes.clone(), &undo, meta.clone()).unwrap();
                assert!(
                    matches!(apply(&mut tx, &mut t, &mut CrashAt(seq, mode)), Err(TxError::Interrupted { .. })),
                    "{what}"
                );
                if codes(&t.0).is_none_or(|c| !c.is_subset(&orig_codes)) {
                    worse += 1;
                }
                let mut back = MemTarget(t.0.clone());
                rollback(&undo, &mut back, false).unwrap();
                assert!(back.0 == orig, "{what}: revertir no devolvió el original exacto");
                let fwd_undo = dir.path().join(format!("{name}-{seq}-{mode:?}-fwd"));
                let mut fwd = MemTarget(orig.clone());
                let mut tx = prepare(&fwd, writes.clone(), &fwd_undo, meta.clone()).unwrap();
                let _ = apply(&mut tx, &mut fwd, &mut CrashAt(seq, mode));
                roll_forward(&fwd_undo, &mut fwd).unwrap();
                assert!(fwd.0 == full.0, "{what}: completar no dio el resultado esperado");
                checked += 1;
            }
        }
    }
    assert!(checked >= 20, "solo {checked} casos");
    eprintln!("{checked} interrupciones comprobadas; {worse} dejan el volumen a medias hasta revertir o completar");
}
