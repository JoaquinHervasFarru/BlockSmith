//! Flujo completo del backend con volúmenes generados por las fixtures.

use std::path::PathBuf;

use blocksmith_fs_core::Progress;
use blocksmith_fs_hfsplus::fixtures::{apply_damage, build_volume, sample_tree, BuildOptions, Damage};
use blocksmith_fs_hfsplus::Volume;

use super::*;
use crate::db::Database;

struct Env {
    core: Core,
    dir: tempfile::TempDir,
}

fn env() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let core = Core::new(Database::in_memory().unwrap(), dir.path().join("data"), dir.path().join("salida"));
    Env { core, dir }
}

fn image(env: &Env, name: &str, damage: Option<Damage>) -> PathBuf {
    let mut img =
        build_volume(&BuildOptions { max_records_per_leaf: Some(6), ..Default::default() }, &sample_tree()).unwrap();
    if let Some(d) = damage {
        apply_damage(&mut img, d).unwrap();
    }
    let p = env.dir.path().join(name);
    std::fs::write(&p, img).unwrap();
    p
}

struct CancelAfter(u32);
impl Progress for CancelAfter {
    fn phase(&mut self, _: &str) {
        self.0 = self.0.saturating_sub(1);
    }
    fn advance(&mut self, _: u64, _: u64) {}
    fn is_cancelled(&self) -> bool {
        self.0 == 0
    }
}

#[test]
fn open_scan_plan_export_report() {
    let e = env();
    let path = image(&e, "dañada.img", Some(Damage::FolderAndThreadLost));
    let src = e.core.open_image(&path).unwrap();
    assert_eq!(src.kind, "raw_image");
    assert_eq!(src.volumes.len(), 1);
    let vol = &src.volumes[0];
    assert_eq!(vol.fs_type, "hfsplus");
    assert_eq!(vol.name.as_deref(), Some("BlockSmith Test"));
    assert_eq!(vol.capabilities.rebuild, "yes");

    // Abrir dos veces devuelve el mismo origen.
    assert_eq!(e.core.open_image(&path).unwrap().id, src.id);
    assert_eq!(e.core.list_sources().unwrap().len(), 1);

    let sid = e.core.scan(vol.id, &mut NullProgress).unwrap();
    let s = e.core.get_session(sid).unwrap();
    assert_eq!(s.status, "scanned");
    assert!(s.counts.critical > 0);
    assert_eq!(e.core.findings(sid).unwrap().len() as i64, s.counts.critical + s.counts.minor + s.counts.cosmetic);
    assert!(e.core.get_volume(vol.id).unwrap().last_session.is_some());

    // Árbol original: la raíz y sus hijos, carpetas primero.
    let root = e.core.tree_children("original", sid, None).unwrap();
    assert_eq!(root[0].name, "BlockSmith Test");
    let kids = e.core.tree_children("original", sid, Some(root[0].id)).unwrap();
    assert!(kids[0].is_folder && !kids.last().unwrap().is_folder);

    let rid = e.core.plan(sid, &mut NullProgress).unwrap();
    let r = e.core.get_rebuild(rid).unwrap();
    assert_eq!(r.status, "planned");
    assert!(r.nodes_after < r.nodes_before);
    assert!(r.changes.iter().any(|c| c.change == "moved_to_recovered" && c.count == 24));
    assert_eq!(e.core.get_session(sid).unwrap().latest_rebuild_id, Some(rid));

    // Árbol reconstruido: «Recovered Items» en la raíz, marcado como recuperado.
    let rroot = e.core.tree_children("rebuilt", rid, None).unwrap();
    let rkids = e.core.tree_children("rebuilt", rid, Some(rroot[0].id)).unwrap();
    let rec = rkids.iter().find(|n| n.name == "Recovered Items").expect("Recovered Items");
    assert_eq!(rec.child_count, 24);
    let moved = e.core.tree_children("rebuilt", rid, Some(rec.id)).unwrap();
    assert!(moved.iter().all(|n| n.change.as_deref() == Some("moved_to_recovered")));

    // La carpeta de destino no existe todavía: se crea al exportar.
    let out = e.dir.path().join("nueva-carpeta").join("reparada.img");
    let res = e.core.export(rid, &out, false, &mut NullProgress).unwrap();
    assert!(res.verified, "{:?}", res.remaining_findings);
    let r = e.core.get_rebuild(rid).unwrap();
    assert_eq!(r.status, "done");
    assert!(r.verified);
    assert_eq!(e.core.get_session(sid).unwrap().status, "exported");
    assert!(e.core.findings(sid).unwrap().iter().all(|f| f.fixed_in_rebuild));
    // Nunca sobrescribe.
    assert!(e.core.export(rid, &out, false, &mut NullProgress).is_err());

    // La imagen reparada se puede abrir y analizar como cualquier otra.
    let src2 = e.core.open_image(&out).unwrap();
    let sid2 = e.core.scan(src2.volumes[0].id, &mut NullProgress).unwrap();
    let s2 = e.core.get_session(sid2).unwrap();
    assert_eq!((s2.counts.critical, s2.counts.minor), (0, 0));

    for fmt in ["html", "json"] {
        let rep = e.core.write_report(sid, fmt, None).unwrap();
        let text = std::fs::read_to_string(&rep.path).unwrap();
        assert!(text.contains("BlockSmith"));
        assert!(text.contains("Recovered Items") || fmt == "json");
    }
    assert_eq!(e.core.reports(sid).unwrap().len(), 2);
    assert_eq!(e.core.list_sessions().unwrap().len(), 2);
}

#[test]
fn export_after_restart_recomputes_plan() {
    let e = env();
    let path = image(&e, "v.img", Some(Damage::ValenceWrong));
    let vol = e.core.open_image(&path).unwrap().volumes[0].id;
    let sid = e.core.scan(vol, &mut NullProgress).unwrap();
    let rid = e.core.plan(sid, &mut NullProgress).unwrap();
    e.core.plans.lock().unwrap().clear(); // como tras reiniciar la app
    let res = e.core.export(rid, &e.dir.path().join("out.img"), false, &mut NullProgress).unwrap();
    assert!(res.verified);
}

#[test]
fn cancelled_scan_is_recorded() {
    let e = env();
    let path = image(&e, "c.img", None);
    let vol = e.core.open_image(&path).unwrap().volumes[0].id;
    let err = e.core.scan(vol, &mut CancelAfter(2)).unwrap_err();
    assert!(err.to_string().contains("cancelada"), "{err}");
    let s = e.core.list_sessions().unwrap();
    assert_eq!(s[0].status, "cancelled");
}

#[test]
fn missing_image_and_unsupported_volumes() {
    let e = env();
    let path = image(&e, "m.img", None);
    let vol = e.core.open_image(&path).unwrap().volumes[0].id;
    std::fs::remove_file(&path).unwrap();
    assert!(!e.core.list_sources().unwrap()[0].exists);
    let err = e.core.scan(vol, &mut NullProgress).unwrap_err();
    assert!(err.to_string().contains("ya no está"), "{err}");
    assert_eq!(e.core.list_sessions().unwrap()[0].status, "failed");

    // Un archivo que no es una imagen reconocible se registra sin volúmenes.
    let junk = e.dir.path().join("basura.bin");
    std::fs::write(&junk, vec![0u8; 1 << 20]).unwrap();
    assert!(e.core.open_image(&junk).unwrap().volumes.is_empty());
    e.core.remove_source(e.core.list_sources().unwrap()[0].id).unwrap();
}

#[test]
fn settings_roundtrip_and_validation() {
    let e = env();
    let mut s = e.core.settings().unwrap();
    assert_eq!(s.theme, "system");
    s.theme = "dark".into();
    assert_eq!(e.core.set_settings(&s).unwrap().theme, "dark");
    s.theme = "verde".into();
    assert!(e.core.set_settings(&s).is_err());
}

#[test]
fn health_flow_with_replay_backend() {
    use blocksmith_health::repo;
    let e = env();
    let replay = e.dir.path().join("replay.json");
    std::fs::write(&replay, r#"{ "devices": [
      { "info": { "path": "/dev/nvme0n1", "model": "Samsung SSD 980 PRO 1TB", "serial": "S5GX", "firmware": "5B2QGXA7", "bus": "nvme",
                  "capacityBytes": 1000204886016, "removable": false, "rotational": false, "isBootDisk": true },
        "sequence": [ { "kind": "read", "detail": { "protocol": "nvme", "overall": "unknown", "temperatureC": 64, "powerOnHours": 6120,
            "percentageUsed": 4, "attributes": [], "source": "", "reasons": [],
            "nvme": { "criticalWarning": 0, "temperatureK": 337, "availableSpare": 100, "spareThreshold": 10, "percentageUsed": 4,
                      "dataUnitsRead": 1, "dataUnitsWritten": 2, "powerCycles": 3, "powerOnHours": 6120, "unsafeShutdowns": 0,
                      "mediaErrors": 0, "errorLogEntries": 0 } } } ] },
      { "info": { "path": "/dev/sdc", "model": "Caja USB", "serial": null, "firmware": null, "bus": "usb",
                  "capacityBytes": 1000000000000, "removable": false, "rotational": null, "isBootDisk": false },
        "sequence": [ { "kind": "unsupported", "detail": "el puente USB no transmite S.M.A.R.T." } ] }
    ] }"#).unwrap();
    std::env::set_var(blocksmith_smart::backends::REPLAY_ENV, &replay);
    assert!(e.core.health_due().unwrap());
    let r = e.core.health_collect(&mut NullProgress).unwrap();
    std::env::remove_var(blocksmith_smart::backends::REPLAY_ENV);
    assert_eq!((r.disks, r.read, r.unsupported), (2, 1, 1));
    assert_eq!(r.new_alerts.len(), 1, "temperatura alta");
    assert!(!e.core.health_due().unwrap(), "recién leído");

    let disks = e.core.health_disks().unwrap();
    let nvme = disks.iter().find(|d| d.bus == "nvme").unwrap();
    assert_eq!(nvme.latest.as_ref().unwrap().nvme.as_ref().unwrap().percentage_used, 4);
    let detail = e.core.health_disk(nvme.id).unwrap();
    assert_eq!((detail.history.len(), detail.alerts.len()), (1, 1));
    let st = e.core.health_status().unwrap();
    assert_eq!((st.open_alerts, st.last_poll.unwrap().by.as_str()), (1, "app"));

    e.core.acknowledge_alert(detail.alerts[0].id).unwrap();
    assert!(e.core.acknowledge_alert(detail.alerts[0].id).is_err());
    assert!(e.core.alerts(true).unwrap().is_empty());

    let mut rules = e.core.alert_rules().unwrap();
    let t = rules.iter_mut().find(|r| r.rule == "TEMP_HIGH").unwrap();
    t.threshold = serde_json::json!({ "celsius": 70 });
    assert_eq!(
        e.core.set_alert_rule(t).unwrap().iter().find(|r| r.rule == "TEMP_HIGH").unwrap().threshold["celsius"],
        70
    );
    t.threshold = serde_json::json!({ "celsius": -5 });
    assert!(e.core.set_alert_rule(t).is_err());
    let _ = repo::POLL_KEY;

    // Ajustes antiguos sin el campo nuevo se siguen leyendo (con el valor por defecto).
    e.core
        .db()
        .set_setting("app", r#"{"outputDir":"/x","theme":"dark","logLevel":"info","exportEncryptedByDefault":true}"#)
        .unwrap();
    let s = e.core.settings().unwrap();
    assert_eq!((s.theme.as_str(), s.health_check_on_start), ("dark", true));
}

// ── F5: reparación en el propio origen ─────────────────────────────────────

fn planned(e: &Env, damage: Damage) -> (PathBuf, i64, i64, Vec<u8>) {
    let path = image(e, &format!("{damage:?}.img"), Some(damage));
    let original = std::fs::read(&path).unwrap();
    let vol = e.core.open_image(&path).unwrap().volumes[0].id;
    let sid = e.core.scan(vol, &mut NullProgress).unwrap();
    let rid = e.core.plan(sid, &mut NullProgress).unwrap();
    (path, sid, rid, original)
}

fn healthy(e: &Env, path: &std::path::Path) -> bool {
    let src = e.core.open_image(path).unwrap();
    let sid = e.core.scan(src.volumes[0].id, &mut NullProgress).unwrap();
    let s = e.core.get_session(sid).unwrap();
    s.counts.critical + s.counts.minor == 0
}

/// Cancela en cuanto empieza la escritura del directorio nuevo.
#[derive(Default)]
struct CancelOnWrite(bool);
impl Progress for CancelOnWrite {
    fn phase(&mut self, name: &str) {
        self.0 |= name == "Escribiendo el directorio nuevo";
    }
    fn advance(&mut self, _: u64, _: u64) {}
    fn is_cancelled(&self) -> bool {
        self.0
    }
}

#[test]
fn repair_in_place_and_undo() {
    let e = env();
    let (path, sid, rid, original) = planned(&e, Damage::FolderAndThreadLost);
    let pre = e.core.preflight(rid).unwrap();
    assert_eq!(pre.mode, "in_process");
    assert!(pre.can_proceed, "{:#?}", pre.checks);
    // Confirmación incorrecta: no se toca nada.
    assert!(e.core.repair_in_place(rid, "otro nombre", &mut NullProgress).is_err());
    assert!(std::fs::read(&path).unwrap() == original);

    let res = e.core.repair_in_place(rid, "BlockSmith Test", &mut NullProgress).unwrap();
    assert!(res.verified, "{:?}", res.remaining_findings);
    assert!(healthy(&e, &path));
    let r = e.core.get_rebuild(rid).unwrap();
    assert_eq!((r.status.as_str(), r.target.as_str(), r.verified), ("done", "in_place", true));
    let txs = e.core.transactions().unwrap();
    assert_eq!((txs[0].status.as_str(), txs[0].can_complete, txs[0].can_rollback), ("verified", false, true));
    // Ya aplicada: no se puede repetir.
    let pre = e.core.preflight(rid).unwrap();
    assert!(!pre.can_proceed && pre.checks.iter().any(|c| c.id == "plan" && c.status == "block"));

    // Deshacer la reparación devuelve la imagen exacta y deja la reconstrucción pendiente.
    e.core.rollback_tx(txs[0].id, false, &mut NullProgress).unwrap();
    assert!(std::fs::read(&path).unwrap() == original);
    assert_eq!(e.core.get_rebuild(rid).unwrap().status, "planned");
    assert_eq!(e.core.get_session(sid).unwrap().status, "rebuilt");
    assert!(e.core.preflight(rid).unwrap().can_proceed);
}

#[test]
fn interrupted_repair_is_detected_and_recoverable() {
    for complete in [false, true] {
        let e = env();
        let (path, _, rid, original) = planned(&e, Damage::ExtentOverlap);
        *e.core.tx_fail_after.lock().unwrap() = Some(2);
        let err = e.core.repair_in_place(rid, "BlockSmith Test", &mut NullProgress).unwrap_err();
        assert!(err.to_string().contains("interrumpida"), "{err}");
        *e.core.tx_fail_after.lock().unwrap() = None;
        let tx = e.core.transactions().unwrap().remove(0);
        assert_eq!((tx.status.as_str(), tx.blocks_written), ("interrupted", 2));
        assert!(tx.can_complete && tx.can_rollback);
        // Mientras haya una transacción a medias, no se puede empezar otra.
        let pre = e.core.preflight(rid).unwrap();
        assert!(pre.checks.iter().any(|c| c.id == "pending_tx" && c.status == "block"));

        // Simula que la app murió a mitad: al arrancar se detecta.
        e.core.db().conn().execute("UPDATE write_transactions SET status = 'writing' WHERE id = ?1", [tx.id]).unwrap();
        assert_eq!(e.core.detect_interrupted().unwrap(), 1);
        assert_eq!(e.core.transactions().unwrap()[0].status, "interrupted");

        if complete {
            let t = e.core.complete_tx(tx.id, &mut NullProgress).unwrap();
            assert_eq!(t.status, "verified");
            assert!(healthy(&e, &path));
        } else {
            let t = e.core.rollback_tx(tx.id, false, &mut NullProgress).unwrap();
            assert_eq!(t.status, "rolled_back");
            assert!(std::fs::read(&path).unwrap() == original);
            // Tras revertir se puede reintentar (varias transacciones por reconstrucción).
            assert!(e.core.repair_in_place(rid, "BlockSmith Test", &mut NullProgress).unwrap().verified);
            assert_eq!(e.core.transactions().unwrap().len(), 2);
        }
    }
}

#[test]
fn cancelling_before_commit_rolls_back() {
    let e = env();
    let (path, _, rid, original) = planned(&e, Damage::ValenceWrong);
    let err = e.core.repair_in_place(rid, "BlockSmith Test", &mut CancelOnWrite::default()).unwrap_err();
    assert!(matches!(err, CoreError::Cancelled), "{err}");
    assert!(std::fs::read(&path).unwrap() == original);
    assert_eq!(e.core.transactions().unwrap()[0].status, "rolled_back");
}

#[test]
fn repair_through_helper_process() {
    let helper = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/blocksmith-helper");
    if !helper.exists() {
        eprintln!("blocksmith-helper no compilado: se omite (cargo build -p blocksmith-helper)");
        return;
    }
    std::env::set_var("BLOCKSMITH_HELPER_PATH", &helper);
    std::env::set_var("BLOCKSMITH_HELPER_ELEVATION", "none");
    let e = env();
    *e.core.force_helper.lock().unwrap() = true;
    let (path, _, rid, _) = planned(&e, Damage::NodeUnreadable);
    assert_eq!(e.core.preflight(rid).unwrap().mode, "helper");
    let res = e.core.repair_in_place(rid, "BlockSmith Test", &mut NullProgress).unwrap();
    assert!(res.verified);
    assert!(healthy(&e, &path));
    let tx = e.core.transactions().unwrap().remove(0);
    assert_eq!((tx.status.as_str(), tx.mode.as_str()), ("verified", "helper"));
    e.core.rollback_tx(tx.id, false, &mut NullProgress).unwrap();
    assert_eq!(e.core.transactions().unwrap()[0].status, "rolled_back");
}

// ── Volúmenes cifrados (F6b) ─────────────────────────────────────────────────

const LUKS_PASS: &str = "clave de prueba";

fn has_cryptsetup() -> bool {
    std::process::Command::new("cryptsetup").arg("--version").output().is_ok_and(|o| o.status.success())
}

/// Volumen HFS+ (opcionalmente dañado) cifrado con LUKS2 por cryptsetup, en frío.
fn luks_image(e: &Env, name: &str, damage: Option<Damage>) -> PathBuf {
    let path = image(e, name, damage);
    let f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    f.set_len(f.metadata().unwrap().len() + (4 << 20)).unwrap();
    let pass = e.dir.path().join("pass");
    std::fs::write(&pass, LUKS_PASS).unwrap();
    let o = std::process::Command::new("cryptsetup")
        .args([
            "reencrypt",
            "--disable-locks",
            "--batch-mode",
            "--encrypt",
            "--type",
            "luks2",
            "--reduce-device-size",
            "4M",
        ])
        .args(["--luks2-metadata-size", "16k", "--luks2-keyslots-size", "1m", "--sector-size", "4096"])
        .args(["--pbkdf", "pbkdf2", "--pbkdf-force-iterations", "1000", "--key-file"])
        .arg(&pass)
        .arg(&path)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    path
}

fn secret(s: &str) -> blocksmith_crypto_layers::Secret {
    blocksmith_crypto_layers::Secret::new(s.as_bytes().to_vec())
}

#[test]
fn encrypted_volume_unlock_scan_export_and_repair() {
    if !has_cryptsetup() {
        eprintln!("cryptsetup no está instalado: se omite");
        return;
    }
    let e = env();
    let path = luks_image(&e, "cifrada.img", Some(Damage::FolderAndThreadLost));
    let original = std::fs::read(&path).unwrap();
    let vol = e.core.open_image(&path).unwrap().volumes.remove(0);
    assert_eq!((vol.fs_type.as_str(), vol.encrypted), ("unknown", true));
    let layer = vol.encryption.as_ref().unwrap();
    assert_eq!((layer.scheme.as_str(), layer.unlocked, layer.keyslots), ("luks2", false, 1));
    assert!(layer.header_ok && layer.backup_headers_ok);

    // Sin clave no se puede analizar; con una clave mala, tampoco.
    assert!(e.core.scan(vol.id, &mut NullProgress).is_err());
    let err = e.core.unlock_volume(vol.id, secret("mala")).unwrap_err().to_string();
    assert!(err.contains("no es correcta"), "{err}");

    let vol = e.core.unlock_volume(vol.id, secret(LUKS_PASS)).unwrap();
    assert_eq!(vol.fs_type, "hfsplus");
    assert_eq!(vol.name.as_deref(), Some("BlockSmith Test"));
    assert!(vol.encryption.as_ref().unwrap().unlocked);
    let sid = e.core.scan(vol.id, &mut NullProgress).unwrap();
    assert!(e.core.get_session(sid).unwrap().counts.critical > 0);
    let rid = e.core.plan(sid, &mut NullProgress).unwrap();

    // Exportación cifrada (por defecto): misma cabecera, se verifica descifrando.
    let out = e.dir.path().join("reparada-cifrada.img");
    let res = e.core.export(rid, &out, false, &mut NullProgress).unwrap();
    assert!(res.verified, "{:?}", res.remaining_findings);
    let exported = std::fs::read(&out).unwrap();
    assert!(exported[..1 << 20] == original[..1 << 20], "la cabecera LUKS debe quedar igual");
    let other = e.core.open_image(&out).unwrap().volumes.remove(0);
    assert_eq!(other.fs_type, "unknown");
    e.core.unlock_volume(other.id, secret(LUKS_PASS)).unwrap();
    let osid = e.core.scan(other.id, &mut NullProgress).unwrap();
    let counts = e.core.get_session(osid).unwrap().counts;
    assert_eq!(counts.critical + counts.minor, 0, "la copia cifrada exportada está sana");

    // Exportación en claro, solo si se pide.
    let plain = e.dir.path().join("reparada-en-claro.img");
    assert!(e.core.export(rid, &plain, true, &mut NullProgress).unwrap().verified);
    let pdev = blocksmith_io::RawImage::open(&plain).unwrap();
    assert!(Volume::open(&pdev).unwrap().is_some(), "en claro es directamente un volumen HFS+");

    // Reparación en el propio origen, cifrando las escrituras; y deshacer.
    let res = e.core.repair_in_place(rid, "BlockSmith Test", &mut NullProgress).unwrap();
    assert!(res.verified, "{:?}", res.remaining_findings);
    let repaired = std::fs::read(&path).unwrap();
    assert!(repaired[..1 << 20] == original[..1 << 20], "la reparación no toca la cabecera");
    let tx = e.core.transactions().unwrap().remove(0);
    e.core.rollback_tx(tx.id, false, &mut NullProgress).unwrap();
    assert!(std::fs::read(&path).unwrap() == original);

    // Al bloquear se olvida la clave.
    let locked = e.core.lock_volume(vol.id).unwrap();
    assert!(!locked.encryption.unwrap().unlocked);
    assert!(e.core.scan(vol.id, &mut NullProgress).is_err());
}

#[test]
fn encryption_header_backup_and_repair() {
    if !has_cryptsetup() {
        return;
    }
    let e = env();
    let path = luks_image(&e, "cabecera.img", None);
    let original = std::fs::read(&path).unwrap();
    let vol = e.core.open_image(&path).unwrap().volumes.remove(0);
    let backup = e.dir.path().join("cabecera.bak");
    e.core.backup_encryption_header(vol.id, &backup).unwrap();
    assert!(e.core.backup_encryption_header(vol.id, &backup).is_err(), "no sobrescribe");

    // Copia secundaria dañada: se ve en la vista 16 y se repara desde la primaria.
    let mut bytes = original.clone();
    bytes[16384 + 700..16384 + 800].fill(0x41);
    std::fs::write(&path, &bytes).unwrap();
    let layers = e.core.encryption_layers().unwrap();
    assert!(!layers[0].backup_headers_ok && layers[0].repairable, "{:?}", layers[0].copies);
    assert!(e.core.repair_encryption_header(vol.id, None, "otro", &mut NullProgress).is_err());
    let name = layers[0].confirm_name.clone();
    assert_eq!(name, format!("volumen {}", vol.id));
    let r = e.core.repair_encryption_header(vol.id, None, &name, &mut NullProgress).unwrap();
    assert!(r.layer.header_ok && r.layer.backup_headers_ok && !r.layer.repairable, "{:?}", r.layer.copies);
    assert!(std::path::Path::new(&r.undo_log_path).exists());

    // Las dos copias perdidas: se restaura la copia de seguridad y el volumen se desbloquea.
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[..64 << 10].fill(0);
    std::fs::write(&path, &bytes).unwrap();
    assert!(e.core.encryption_layers().unwrap()[0].copies.iter().all(|c| !c.ok));
    assert!(e.core.repair_encryption_header(vol.id, None, &name, &mut NullProgress).is_err());
    e.core.repair_encryption_header(vol.id, Some(&backup), &name, &mut NullProgress).unwrap();
    let v = e.core.unlock_volume(vol.id, secret(LUKS_PASS)).unwrap();
    assert_eq!(v.fs_type, "hfsplus");
    // Una copia de seguridad de otro volumen se rechaza.
    let other = luks_image(&e, "otro.img", None);
    let ovol = e.core.open_image(&other).unwrap().volumes.remove(0);
    let err =
        e.core.repair_encryption_header(ovol.id, Some(&backup), &format!("volumen {}", ovol.id), &mut NullProgress);
    assert!(err.is_err());
}

#[test]
fn encrypted_repair_through_helper_is_verified_by_the_app() {
    let helper = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/blocksmith-helper");
    if !helper.exists() || !has_cryptsetup() {
        return;
    }
    std::env::set_var("BLOCKSMITH_HELPER_PATH", &helper);
    std::env::set_var("BLOCKSMITH_HELPER_ELEVATION", "none");
    let e = env();
    *e.core.force_helper.lock().unwrap() = true;
    let path = luks_image(&e, "helper.img", Some(Damage::NodeUnreadable));
    let vol = e.core.open_image(&path).unwrap().volumes.remove(0);
    e.core.unlock_volume(vol.id, secret(LUKS_PASS)).unwrap();
    let sid = e.core.scan(vol.id, &mut NullProgress).unwrap();
    let rid = e.core.plan(sid, &mut NullProgress).unwrap();
    assert_eq!(e.core.preflight(rid).unwrap().mode, "helper");
    let res = e.core.repair_in_place(rid, "BlockSmith Test", &mut NullProgress).unwrap();
    assert!(res.verified, "{:?}", res.remaining_findings);
    assert_eq!(e.core.transactions().unwrap()[0].status, "verified");
}

#[test]
fn bitlocker_volume_unlock_and_metadata_repair() {
    use blocksmith_crypto_layers::bitlocker::fixtures;
    const RP: &str = "000011-000022-000033-000044-000055-000066-000077-000088";
    let e = env();
    // Volumen en claro con un sector de arranque NTFS (el contenido de BitLocker habitual).
    let mut plain: Vec<u8> = (0..8usize << 20).map(|i| (i % 251) as u8).collect();
    plain[3..11].copy_from_slice(b"NTFS    ");
    let b = fixtures::build(&plain, &fixtures::Options { recovery_password: Some(RP), ..Default::default() });
    let path = e.dir.path().join("bitlocker.img");
    std::fs::write(&path, &b.image).unwrap();

    let vol = e.core.open_image(&path).unwrap().volumes.remove(0);
    assert_eq!((vol.fs_type.as_str(), vol.encrypted), ("unknown", true));
    let layer = vol.encryption.unwrap();
    assert_eq!(layer.scheme, "bitlocker");
    assert!(layer.protectors.contains(&"recovery".to_string()), "{:?}", layer.protectors);
    assert_eq!(layer.copies.len(), 3);

    let err = e.core.unlock_volume(vol.id, secret("000011-000022-000033-000044-000055-000066-000077-000099"));
    assert!(err.unwrap_err().to_string().contains("no es correcta"));
    let v = e.core.unlock_volume(vol.id, secret(RP)).unwrap();
    assert_eq!(v.fs_type, "ntfs", "dentro hay NTFS");
    assert!(e.core.backup_encryption_header(vol.id, &e.dir.path().join("x.bak")).is_err());

    // Copia 2 de los metadatos dañada: se repara a partir de las buenas.
    let mut img = std::fs::read(&path).unwrap();
    let o = b.metadata_offsets[1] as usize;
    img[o + 300..o + 400].fill(0x13);
    std::fs::write(&path, &img).unwrap();
    let l = e.core.encryption_layers().unwrap().remove(0);
    assert!(!l.backup_headers_ok && l.repairable, "{:?}", l.copies);
    let r = e.core.repair_encryption_header(vol.id, None, &l.confirm_name, &mut NullProgress).unwrap();
    assert!(r.layer.copies.iter().all(|c| c.ok), "{:?}", r.layer.copies);
    assert!(std::fs::read(&path).unwrap() == b.image);
}

#[test]
fn fscrypt_is_reported_without_locking_the_volume() {
    let e = env();
    let img = e.dir.path().join("ext4.img");
    std::fs::File::create(&img).unwrap().set_len(16 << 20).unwrap();
    let Ok(o) = std::process::Command::new("mkfs.ext4").args(["-q", "-O", "encrypt", "-F"]).arg(&img).output() else {
        return;
    };
    if !o.status.success() {
        return;
    }
    let v = e.core.open_image(&img).unwrap().volumes.remove(0);
    assert_eq!((v.fs_type.as_str(), v.encrypted), ("ext4", false));
    assert_eq!(v.encryption.as_ref().unwrap().scheme, "fscrypt");
    assert!(e.core.encryption_layers().unwrap().is_empty(), "no es una cabecera que reparar");
}

// ── F6: ext4 ───────────────────────────────────────────────────────────────

fn tool_ok(cmd: &str, args: &[&str]) -> bool {
    std::process::Command::new(cmd).args(args).output().map(|o| o.status.success()).unwrap_or(false)
}

/// ext4 creado por mkfs.ext4 con contenido y dañado con debugfs: una carpeta queda
/// desconectada y un archivo con el contador de enlaces mal. `None` sin e2fsprogs.
fn ext4_image(e: &Env, name: &str) -> Option<PathBuf> {
    let src = e.dir.path().join(format!("{name}.src"));
    for d in ["docs/viejos", "fotos"] {
        std::fs::create_dir_all(src.join(d)).unwrap();
    }
    std::fs::write(src.join("leeme.txt"), "hola ext4").unwrap();
    std::fs::write(src.join("docs/viejos/carta.txt"), "x".repeat(70_000)).unwrap();
    std::fs::write(src.join("fotos/a.jpg"), vec![7u8; 9000]).unwrap();
    let img = e.dir.path().join(name);
    std::fs::File::create(&img).unwrap().set_len(24 << 20).unwrap();
    let (src_s, img_s) = (src.to_str().unwrap(), img.to_str().unwrap());
    if !tool_ok("mkfs.ext4", &["-q", "-F", "-L", "BSEXT4", "-d", src_s, img_s]) {
        return None;
    }
    let script = e.dir.path().join(format!("{name}.debugfs"));
    std::fs::write(&script, "unlink /docs/viejos\nsif /leeme.txt links_count 4\n").unwrap();
    assert!(tool_ok("debugfs", &["-w", "-f", script.to_str().unwrap(), img_s]));
    Some(img)
}

fn e2fsck_clean(path: &std::path::Path) -> bool {
    tool_ok("e2fsck", &["-fn", path.to_str().unwrap()])
}

#[test]
fn ext4_scan_plan_export_and_repair_in_place() {
    let e = env();
    let Some(path) = ext4_image(&e, "ext4.img") else { return };
    if !tool_ok("e2fsck", &["-V"]) {
        return;
    }
    assert!(!e2fsck_clean(&path), "el daño debe verlo también e2fsck");
    let original = std::fs::read(&path).unwrap();
    let v = e.core.open_image(&path).unwrap().volumes.remove(0);
    assert_eq!((v.fs_type.as_str(), v.name.as_deref()), ("ext4", Some("BSEXT4")));
    assert_eq!((v.capabilities.scan, v.capabilities.rebuild, v.capabilities.write_in_place), ("yes", "yes", "yes"));
    assert!(v.journaled);

    let sid = e.core.scan(v.id, &mut NullProgress).unwrap();
    let codes: Vec<String> = e.core.findings(sid).unwrap().into_iter().map(|f| f.code).collect();
    assert!(codes.iter().any(|c| c == "EXT4_DIR_DISCONNECTED"), "{codes:?}");
    assert!(codes.iter().any(|c| c == "EXT4_LINK_COUNT"), "{codes:?}");
    let root = e.core.tree_children("original", sid, None).unwrap();
    let kids = e.core.tree_children("original", sid, Some(root[0].id)).unwrap();
    assert!(kids.iter().any(|k| k.name == "leeme.txt"), "{kids:?}");

    let rid = e.core.plan(sid, &mut NullProgress).unwrap();
    let r = e.core.get_rebuild(rid).unwrap();
    assert!(r.changes.iter().any(|c| c.change == "moved_to_recovered"), "{:?}", r.changes);
    let rroot = e.core.tree_children("rebuilt", rid, None).unwrap();
    let rkids = e.core.tree_children("rebuilt", rid, Some(rroot[0].id)).unwrap();
    let lf = rkids.iter().find(|n| n.name == "lost+found").expect("lost+found");
    assert!(e.core.tree_children("rebuilt", rid, Some(lf.id)).unwrap().iter().any(|n| n.is_folder));

    // Exportación a imagen nueva: verificada por BlockSmith y por e2fsck.
    let out = e.dir.path().join("ext4-reparada.img");
    let res = e.core.export(rid, &out, false, &mut NullProgress).unwrap();
    assert!(res.verified, "{:?}", res.remaining_findings);
    assert!(e2fsck_clean(&out));
    assert!(std::fs::read(&path).unwrap() == original, "exportar no toca el origen");

    // Escritura directa en el origen, con deshacer.
    let pre = e.core.preflight(rid).unwrap();
    assert!(pre.can_proceed, "{:#?}", pre.checks);
    let res = e.core.repair_in_place(rid, "BSEXT4", &mut NullProgress).unwrap();
    assert!(res.verified, "{:?}", res.remaining_findings);
    assert!(e2fsck_clean(&path));
    assert!(std::fs::read(&path).unwrap() == std::fs::read(&out).unwrap(), "mismo resultado que la exportación");
    let txs = e.core.transactions().unwrap();
    e.core.rollback_tx(txs[0].id, false, &mut NullProgress).unwrap();
    assert!(std::fs::read(&path).unwrap() == original);
}

/// Volumen dañado cuyo journal tiene pendiente la creación de `/nuevo/desde-journal.txt`:
/// se hace la misma operación con debugfs en una copia y los bloques que cambian se
/// escriben como transacciones en el journal del original. `None` sin e2fsprogs.
fn ext4_with_pending_journal(e: &Env, name: &str) -> Option<(PathBuf, Vec<u8>)> {
    let path = ext4_image(e, name)?;
    let bs = 4096;
    let copy = e.dir.path().join(format!("{name}.copia"));
    std::fs::copy(&path, &copy).unwrap();
    let content = b"solo existo en el journal\n".repeat(300);
    let host = e.dir.path().join(format!("{name}.txt"));
    std::fs::write(&host, &content).unwrap();
    let script = e.dir.path().join(format!("{name}.mk"));
    std::fs::write(&script, format!("mkdir /nuevo\nwrite {} /nuevo/desde-journal.txt\n", host.display())).unwrap();
    assert!(tool_ok("debugfs", &["-w", "-f", script.to_str().unwrap(), copy.to_str().unwrap()]));
    let (a, b) = (std::fs::read(&path).unwrap(), std::fs::read(&copy).unwrap());
    // Todo lo que cambia salvo el superbloque (sus contadores no se registran en el journal).
    let changed: Vec<usize> =
        (1..a.len() / bs).filter(|i| a[i * bs..(i + 1) * bs] != b[i * bs..(i + 1) * bs]).collect();
    assert!(changed.len() >= 4, "{changed:?}");
    let blocks = e.dir.path().join(format!("{name}.bloques"));
    std::fs::write(&blocks, changed.iter().flat_map(|i| b[i * bs..(i + 1) * bs].to_vec()).collect::<Vec<u8>>())
        .unwrap();
    let list = changed.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(",");
    let j = e.dir.path().join(format!("{name}.jw"));
    std::fs::write(&j, format!("jo -c\njw -b {list} {}\njc\n", blocks.display())).unwrap();
    assert!(tool_ok("debugfs", &["-w", "-f", j.to_str().unwrap(), path.to_str().unwrap()]));
    Some((path, content))
}

fn debugfs_cat(img: &std::path::Path, file: &str) -> Vec<u8> {
    std::process::Command::new("debugfs")
        .args(["-R", &format!("cat {file}"), img.to_str().unwrap()])
        .output()
        .unwrap()
        .stdout
}

#[test]
fn ext4_pending_journal_is_replayed_on_a_copy() {
    let e = env();
    let Some((path, content)) = ext4_with_pending_journal(&e, "journal.img") else { return };
    let original = std::fs::read(&path).unwrap();
    assert!(debugfs_cat(&path, "/nuevo/desde-journal.txt").is_empty(), "antes de reproducir no existe");

    let v = e.core.open_image(&path).unwrap().volumes.remove(0);
    let sid = e.core.scan(v.id, &mut NullProgress).unwrap();
    let findings = e.core.findings(sid).unwrap();
    let pending = findings.iter().find(|f| f.code == "EXT4_JOURNAL_PENDING").expect("journal pendiente");
    assert_eq!(pending.severity, "minor");
    assert!(pending.message.contains("1 transacción sin aplicar"), "{}", pending.message);
    assert!(findings.iter().any(|f| f.code == "EXT4_DIR_DISCONNECTED"), "el daño sigue a la vista");
    assert_eq!(e.core.get_volume(v.id).unwrap().journal_state, "pending");
    // El análisis ve lo que solo está en el journal.
    let root = e.core.tree_children("original", sid, None).unwrap();
    let kids = e.core.tree_children("original", sid, Some(root[0].id)).unwrap();
    let nuevo = kids.iter().find(|k| k.name == "nuevo").expect("carpeta del journal");
    assert_eq!(e.core.tree_children("original", sid, Some(nuevo.id)).unwrap()[0].name, "desde-journal.txt");

    let rid = e.core.plan(sid, &mut NullProgress).unwrap();
    let diff = e.core.diff(rid).unwrap();
    assert_eq!(diff[0].change, "journal_replayed", "{diff:?}");
    assert!(diff.iter().any(|d| d.change == "moved_to_recovered"));
    assert!(std::fs::read(&path).unwrap() == original, "analizar y planificar no tocan el origen");

    let out = e.dir.path().join("journal-reparada.img");
    let res = e.core.export(rid, &out, false, &mut NullProgress).unwrap();
    assert!(res.verified, "{:?}", res.remaining_findings);
    assert!(e2fsck_clean(&out));
    assert_eq!(debugfs_cat(&out, "/nuevo/desde-journal.txt"), content);

    let pre = e.core.preflight(rid).unwrap();
    assert!(pre.can_proceed, "{:#?}", pre.checks);
    assert!(pre.checks.iter().any(|c| c.id == "journal" && c.status == "ok"));
    let res = e.core.repair_in_place(rid, "BSEXT4", &mut NullProgress).unwrap();
    assert!(res.verified, "{:?}", res.remaining_findings);
    assert!(e2fsck_clean(&path));
    assert_eq!(debugfs_cat(&path, "/nuevo/desde-journal.txt"), content);
    let txs = e.core.transactions().unwrap();
    e.core.rollback_tx(txs[0].id, false, &mut NullProgress).unwrap();
    assert!(std::fs::read(&path).unwrap() == original);
}

#[test]
fn ext4_recovery_flag_with_empty_journal_is_cleared() {
    let e = env();
    let Some(path) = ext4_image(&e, "flag.img") else { return };
    assert!(tool_ok("debugfs", &["-w", "-R", "feature needs_recovery", path.to_str().unwrap()]));
    let v = e.core.open_image(&path).unwrap().volumes.remove(0);
    let sid = e.core.scan(v.id, &mut NullProgress).unwrap();
    let f = e.core.findings(sid).unwrap();
    assert!(f.iter().any(|f| f.code == "EXT4_JOURNAL_PENDING" && f.message.contains("vacío")), "{f:?}");
    let rid = e.core.plan(sid, &mut NullProgress).unwrap();
    assert_eq!(e.core.diff(rid).unwrap()[0].change, "journal_replayed");
    let out = e.dir.path().join("flag-reparada.img");
    assert!(e.core.export(rid, &out, false, &mut NullProgress).unwrap().verified);
    assert!(e2fsck_clean(&out));
}

// ── F7: NTFS ───────────────────────────────────────────────────────────────

/// ¿Se pueden crear volúmenes NTFS con contenido aquí? (mkntfs, ntfs-3g, FUSE y root).
fn can_make_ntfs() -> bool {
    tool_ok("mkntfs", &["--version"])
        && std::path::Path::new("/dev/fuse").exists()
        && std::process::Command::new("id")
            .arg("-u")
            .output()
            .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "0")
}

/// Modifica un registro de la MFT como lo haría NTFS (sin fixups, cambio y vuelta a proteger).
fn patch_ntfs_record(img: &mut [u8], n: u64, change: impl FnOnce(&mut Vec<u8>)) {
    use blocksmith_fs_ntfs::mft::{apply_fixups, protect};
    let (off, rs) = {
        let dev = blocksmith_io::MemoryDevice::new(img.to_vec());
        let fs = blocksmith_fs_ntfs::Ntfs::open(&dev).unwrap().unwrap();
        (fs.record_offset(n).unwrap() as usize, fs.record_size() as usize)
    };
    let mut b = img[off..off + rs].to_vec();
    apply_fixups(&mut b).unwrap();
    change(&mut b);
    protect(&mut b).unwrap();
    img[off..off + rs].copy_from_slice(&b);
}

fn ntfs_lookup(img: &[u8], path: &str) -> u64 {
    let dev = blocksmith_io::MemoryDevice::new(img.to_vec());
    let fs = blocksmith_fs_ntfs::Ntfs::open(&dev).unwrap().unwrap();
    let mut cur = 5;
    for part in path.split('/').filter(|p| !p.is_empty()) {
        let f = fs.file(cur).unwrap();
        let e = fs.read_dir(&f).entries.into_iter().find(|e| e.name.name == part).unwrap();
        cur = e.reference & 0xFFFF_FFFF_FFFF;
    }
    cur
}

#[test]
fn ntfs_scan_plan_export_and_repair_in_place() {
    if !can_make_ntfs() {
        return;
    }
    let e = env();
    let path = e.dir.path().join("ntfs.img");
    std::fs::File::create(&path).unwrap().set_len(32 << 20).unwrap();
    assert!(tool_ok("mkntfs", &["-q", "-F", "-f", "-L", "BSNTFS", path.to_str().unwrap()]));
    let m = e.dir.path().join("m");
    std::fs::create_dir_all(&m).unwrap();
    assert!(tool_ok("ntfs-3g", &[path.to_str().unwrap(), m.to_str().unwrap()]));
    std::fs::create_dir_all(m.join("docs/viejos")).unwrap();
    std::fs::write(m.join("leeme.txt"), "hola ntfs").unwrap();
    std::fs::write(m.join("docs/viejos/carta.txt"), "x".repeat(70_000)).unwrap();
    for i in 0..300 {
        std::fs::write(m.join(format!("docs/f{i:04}.txt")), format!("{i}")).unwrap();
    }
    assert!(tool_ok("umount", &[m.to_str().unwrap()]));
    // Daños: «carta.txt» dice estar en un registro que no es carpeta; «leeme.txt», 4 enlaces.
    let mut img = std::fs::read(&path).unwrap();
    let carta = ntfs_lookup(&img, "/docs/viejos/carta.txt");
    let leeme = ntfs_lookup(&img, "/leeme.txt");
    patch_ntfs_record(&mut img, carta, |r| {
        let v = fn_value_offset(r);
        r[v..v + 8].copy_from_slice(&leeme.to_le_bytes());
    });
    patch_ntfs_record(&mut img, leeme, |r| r[0x12..0x14].copy_from_slice(&4u16.to_le_bytes()));
    std::fs::write(&path, &img).unwrap();
    let original = img;

    let v = e.core.open_image(&path).unwrap().volumes.remove(0);
    assert_eq!((v.fs_type.as_str(), v.name.as_deref()), ("ntfs", Some("BSNTFS")));
    assert_eq!((v.capabilities.scan, v.capabilities.rebuild, v.capabilities.write_in_place), ("yes", "yes", "yes"));
    let sid = e.core.scan(v.id, &mut NullProgress).unwrap();
    let codes: Vec<String> = e.core.findings(sid).unwrap().into_iter().map(|f| f.code).collect();
    assert!(codes.iter().any(|c| c == "NTFS_PARENT_INVALID"), "{codes:?}");
    assert!(codes.iter().any(|c| c == "NTFS_LINK_COUNT"), "{codes:?}");
    let root = e.core.tree_children("original", sid, None).unwrap();
    let kids = e.core.tree_children("original", sid, Some(root[0].id)).unwrap();
    assert!(kids.iter().any(|k| k.name == "leeme.txt"), "{kids:?}");

    let rid = e.core.plan(sid, &mut NullProgress).unwrap();
    let r = e.core.get_rebuild(rid).unwrap();
    assert!(r.changes.iter().any(|c| c.change == "moved_to_recovered"), "{:?}", r.changes);
    let rroot = e.core.tree_children("rebuilt", rid, None).unwrap();
    let rkids = e.core.tree_children("rebuilt", rid, Some(rroot[0].id)).unwrap();
    let found = rkids.iter().find(|n| n.name == "found.000").expect("found.000");
    assert_eq!(e.core.tree_children("rebuilt", rid, Some(found.id)).unwrap()[0].name, "carta.txt");

    let out = e.dir.path().join("ntfs-reparada.img");
    let res = e.core.export(rid, &out, false, &mut NullProgress).unwrap();
    assert!(res.verified, "{:?}", res.remaining_findings);
    assert!(std::fs::read(&path).unwrap() == original, "exportar no toca el origen");
    // ntfs-3g monta la imagen reparada y lee el archivo recuperado.
    let m2 = e.dir.path().join("m2");
    std::fs::create_dir_all(&m2).unwrap();
    assert!(tool_ok("ntfs-3g", &["-o", "ro", out.to_str().unwrap(), m2.to_str().unwrap()]));
    let carta_txt = std::fs::read_to_string(m2.join("found.000/carta.txt"));
    let _ = std::process::Command::new("umount").arg(&m2).output();
    assert_eq!(carta_txt.unwrap(), "x".repeat(70_000));

    let pre = e.core.preflight(rid).unwrap();
    assert!(pre.can_proceed, "{:#?}", pre.checks);
    let res = e.core.repair_in_place(rid, "BSNTFS", &mut NullProgress).unwrap();
    assert!(res.verified, "{:?}", res.remaining_findings);
    assert!(std::fs::read(&path).unwrap() == std::fs::read(&out).unwrap(), "mismo resultado que la exportación");
    let txs = e.core.transactions().unwrap();
    e.core.rollback_tx(txs[0].id, false, &mut NullProgress).unwrap();
    assert!(std::fs::read(&path).unwrap() == original);
}

/// Offset del valor del primer $FILE_NAME en un registro sin fixups.
fn fn_value_offset(rec: &[u8]) -> usize {
    let mut p = u16::from_le_bytes([rec[0x14], rec[0x15]]) as usize;
    loop {
        let t = u32::from_le_bytes(rec[p..p + 4].try_into().unwrap());
        let len = u32::from_le_bytes(rec[p + 4..p + 8].try_into().unwrap()) as usize;
        if t == 0x30 {
            return p + u16::from_le_bytes([rec[p + 0x14], rec[p + 0x15]]) as usize;
        }
        p += len;
    }
}
