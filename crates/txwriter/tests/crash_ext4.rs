//! Cortes durante la escritura directa de una reconstrucción ext4 (volúmenes creados por
//! mkfs.ext4 y dañados con debugfs), con el plan que calcula la app. Con journal, la
//! reparación va en una transacción del journal; sin él (ext2), en un orden que evita
//! estados incoherentes. En cada corte posible, limpio o a medias, se exige que
//! - tras la recuperación normal (reproducir el journal, como al montar) el volumen no
//!   tenga problemas que no tuviera; la única excepción admitida es partir en dos la
//!   última escritura del superbloque (1024 bytes) en un disco de sectores de 512 bytes,
//!   que deja su suma desfasada y e2fsck corrige recalculándola,
//! - revertir devuelva exactamente el original,
//! - completar dé exactamente el mismo resultado que la escritura sin cortes,
//! - y ese resultado lo den por sano BlockSmith y e2fsck.
#![cfg(unix)]

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

use blocksmith_fs_core::{Progress, Severity, WritePhase};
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

/// Códigos no cosméticos que ve BlockSmith tras la recuperación normal del volumen
/// (reproducir el journal, como al montarlo o con e2fsck), sin contar el propio aviso de
/// journal pendiente. `None` si ya no se reconoce como ext4.
fn codes(img: &[u8]) -> Option<BTreeSet<String>> {
    let dev = MemoryDevice::new(img.to_vec());
    let a = blocksmith_engine::analyze(&dev, &mut Quiet, false).ok()??;
    Some(
        a.result
            .findings
            .iter()
            .filter(|f| f.severity != Severity::Cosmetic && f.code != "EXT4_JOURNAL_PENDING")
            .map(|f| f.code.clone())
            .collect(),
    )
}

fn e2fsck_clean(dir: &Path, img: &[u8]) -> bool {
    let p = dir.join("check.img");
    std::fs::write(&p, img).unwrap();
    ok("e2fsck", &["-fn", p.to_str().unwrap()])
}

/// Deja pendiente en el journal la creación de `/nuevo/j.txt`: la misma operación en una
/// copia y los bloques que cambian (salvo el superbloque), como una transacción.
fn pending_journal(dir: &Path, img: &Path) {
    let copy = dir.join("copia.img");
    std::fs::copy(img, &copy).unwrap();
    let host = dir.join("j.txt");
    std::fs::write(&host, "del journal\n".repeat(900)).unwrap();
    let mk = dir.join("mk.debugfs");
    std::fs::write(&mk, format!("mkdir /nuevo\nwrite {} /nuevo/j.txt\n", host.display())).unwrap();
    assert!(ok("debugfs", &["-w", "-f", mk.to_str().unwrap(), copy.to_str().unwrap()]));
    let (a, b) = (std::fs::read(img).unwrap(), std::fs::read(&copy).unwrap());
    let bs = 4096;
    let changed: Vec<usize> =
        (1..a.len() / bs).filter(|i| a[i * bs..(i + 1) * bs] != b[i * bs..(i + 1) * bs]).collect();
    let blocks = dir.join("bloques.bin");
    std::fs::write(&blocks, changed.iter().flat_map(|i| b[i * bs..(i + 1) * bs].to_vec()).collect::<Vec<u8>>())
        .unwrap();
    let list = changed.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(",");
    let jw = dir.join("jw.debugfs");
    std::fs::write(&jw, format!("jo -c\njw -b {list} {}\njc\n", blocks.display())).unwrap();
    assert!(ok("debugfs", &["-w", "-f", jw.to_str().unwrap(), img.to_str().unwrap()]));
}

/// Volumen de 8 MB con contenido y el daño indicado (órdenes de debugfs).
fn volume(dir: &Path, name: &str, mkfs: &[&str], damage: &str, journal: bool) -> Vec<u8> {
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
    if journal {
        pending_journal(dir, &img);
    }
    std::fs::read(&img).unwrap()
}

#[test]
fn interruption_at_every_write_is_recoverable() {
    if !ok("mkfs.ext4", &["-V"]) || !ok("debugfs", &["-V"]) || !ok("e2fsck", &["-V"]) {
        eprintln!("sin e2fsprogs: se omite");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    #[allow(clippy::type_complexity)]
    let cases: [(&str, &[&str], &str, bool); 5] = [
        ("desconectada", &[], "unlink /a/b\nsif /d/x links_count 7\n", false),
        ("bloques compartidos", &[], "sif /a/f3.txt block[2] 0\nsif /e mode 0100644\n", false),
        ("ext3", &["-t", "ext3", "-O", "^metadata_csum"], "unlink /a/b\nfreeb 300 20\n", false),
        // Sin journal: se escribe directamente.
        ("ext2", &["-t", "ext2"], "unlink /a/b\nsif /d/x links_count 7\n", false),
        // Con el journal pendiente: primero su reproducción y después la reparación.
        ("journal pendiente", &[], "unlink /a/b\nsif /d/x links_count 7\n", true),
    ];
    let (mut checked, mut worse) = (0, 0);
    for (name, mkfs, damage, journal) in cases {
        let case_dir = dir.path().join(name.replace(' ', "-"));
        std::fs::create_dir_all(&case_dir).unwrap();
        let orig = volume(&case_dir, name, mkfs, damage, journal);
        let orig_codes = codes(&orig).expect("ext4");
        assert!(!orig_codes.is_empty(), "{name}: el daño no se detecta");
        let dev = MemoryDevice::new(orig.clone());
        let plan = blocksmith_engine::analyze(&dev, &mut Quiet, true).unwrap().unwrap().plan.unwrap();
        let journaled = plan.writes.iter().any(|w| w.label == "journal: transacción confirmada");
        assert_eq!(journaled, name != "ext2", "{name}: transacción del journal");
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
                let now = codes(&t.0);
                if now.as_ref().is_none_or(|c| !c.is_subset(&orig_codes)) {
                    worse += 1;
                    let extra: Vec<_> = now.map(|c| c.difference(&orig_codes).cloned().collect()).unwrap_or_default();
                    let last_sb = seq as usize + 1 == writes.len() && writes[seq as usize].label == "superbloque";
                    assert!(
                        mode == Control::Torn && last_sb && extra == ["EXT4_SB_CHECKSUM"],
                        "{what}: deja problemas nuevos {extra:?}"
                    );
                    eprintln!("  {what}: {extra:?} (admitido)");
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
