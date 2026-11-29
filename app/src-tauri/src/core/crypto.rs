//! Volúmenes cifrados: detección, desbloqueo en memoria, vista descifrada y
//! reparación de cabeceras (vista 16).
//!
//! Las claves solo viven en memoria, dentro de [`UnlockedLayer`], mientras la app está
//! abierta o hasta que el usuario vuelve a bloquear el volumen. Nunca se guardan en la
//! base de datos ni se pasan al helper: al helper solo le llegan sectores ya cifrados.

use std::path::Path;

use blocksmith_crypto_layers::{detect, luks, CryptoError, EncryptionInfo, Layer, Secret, UnlockedLayer};
use blocksmith_fs_core::{BlockWrite, Progress, RebuildPlan, WritePhase};
use blocksmith_fs_hfsplus::volume::volume_name;
use blocksmith_fs_hfsplus::Volume;
use blocksmith_helper::{sha256_hex, HelperEvent, Job};
use blocksmith_io::{open_image, BlockDevice, IoError, IoResult};
use blocksmith_txwriter::device::assess;
use blocksmith_txwriter::{apply, prepare, FileTarget, PlannedWrite, TxMeta};
use rusqlite::{params, OptionalExtension};

use super::dto::{EncryptionLayerDto, HeaderRepairDto};
use super::{now, Core, CoreError, CoreResult, VolumeLocation};

/// Partición dentro de un dispositivo, con el dispositivo en propiedad.
pub(crate) struct PartView {
    inner: Box<dyn BlockDevice>,
    start: u64,
    len: u64,
}

impl PartView {
    pub(crate) fn open(loc: &VolumeLocation) -> CoreResult<Self> {
        if !Path::new(&loc.path).exists() {
            return Err(CoreError::Invalid(format!("la imagen ya no está en {}", loc.path)));
        }
        let inner = open_image(&loc.path)?;
        if loc.offset + loc.length > inner.len() {
            return Err(CoreError::Invalid("el volumen ya no cabe en el origen".into()));
        }
        Ok(Self { inner, start: loc.offset, len: loc.length })
    }
}

impl BlockDevice for PartView {
    fn len(&self) -> u64 {
        self.len
    }
    fn sector_size(&self) -> u32 {
        self.inner.sector_size()
    }
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> IoResult<()> {
        if offset + buf.len() as u64 > self.len {
            return Err(IoError::OutOfBounds { offset, len: buf.len() as u64 });
        }
        self.inner.read_exact_at(self.start + offset, buf)
    }
}

fn crypto_err(e: CryptoError) -> CoreError {
    match e {
        CryptoError::WrongSecret => CoreError::Invalid("la contraseña o la clave no es correcta".into()),
        CryptoError::Io(io) => io.into(),
        other => CoreError::Invalid(other.to_string()),
    }
}

fn scheme_str(info: &EncryptionInfo) -> String {
    serde_json::to_value(info.scheme).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default()
}

impl Core {
    /// Capa desbloqueada de un volumen, si la hay.
    pub(crate) fn unlocked_layer(&self, volume_id: i64) -> Option<UnlockedLayer> {
        self.unlocked.lock().expect("claves en memoria").get(&volume_id).cloned()
    }

    fn is_encrypted(&self, volume_id: i64) -> CoreResult<bool> {
        Ok(self.db().conn().query_row("SELECT encrypted FROM volumes WHERE id = ?1", [volume_id], |r| r.get(0))?)
    }

    /// El volumen tal como lo ve su sistema de archivos: la partición o, si está
    /// cifrada, su vista descifrada (hace falta haberla desbloqueado antes).
    pub(crate) fn volume_device(&self, volume_id: i64, loc: &VolumeLocation) -> CoreResult<Box<dyn BlockDevice>> {
        let part = PartView::open(loc)?;
        if !self.is_encrypted(volume_id)? {
            return Ok(Box::new(part));
        }
        match self.unlocked_layer(volume_id) {
            Some(layer) => Ok(Box::new(layer.device(part))),
            None => Err(CoreError::Invalid(
                "el volumen está cifrado: desbloquéalo antes con su contraseña o su clave".into(),
            )),
        }
    }

    /// Convierte un plan sobre la vista descifrada en el plan equivalente sobre la
    /// partición cifrada. Si el volumen no está cifrado, devuelve el mismo plan.
    pub(crate) fn plan_for_target(
        &self,
        volume_id: i64,
        loc: &VolumeLocation,
        plan: &RebuildPlan,
    ) -> CoreResult<RebuildPlan> {
        match self.unlocked_layer(volume_id) {
            Some(layer) if self.is_encrypted(volume_id)? => {
                let part = PartView::open(loc)?;
                blocksmith_rebuilder::encrypt_plan(plan, &layer, &part).map_err(crypto_err)
            }
            _ => Ok(plan.clone()),
        }
    }

    /// Guarda en la base de datos lo detectado de una capa de cifrado (nunca claves).
    pub(crate) fn store_layer(&self, volume_id: i64, info: &EncryptionInfo) -> CoreResult<()> {
        let protectors: Vec<serde_json::Value> =
            info.protectors.iter().filter_map(|p| serde_json::to_value(p).ok()).collect();
        let c = self.db().conn();
        c.execute("DELETE FROM encryption_layers WHERE volume_id = ?1", [volume_id])?;
        c.execute(
            "INSERT INTO encryption_layers (volume_id, scheme, cipher, header_ok, backup_headers_ok, protectors_json,
                detected_at, uuid, label, keyslots, data_offset, copies_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                volume_id,
                scheme_str(info),
                info.cipher,
                info.header_ok,
                info.backup_headers_ok,
                serde_json::to_string(&protectors).unwrap_or_default(),
                now(),
                info.uuid,
                info.label,
                info.keyslots,
                info.data_offset as i64,
                serde_json::to_string(&info.copies).unwrap_or_default(),
            ],
        )?;
        // fscrypt cifra carpetas sueltas: el volumen se sigue pudiendo leer sin clave.
        if info.scheme != blocksmith_crypto_layers::SchemeKind::Fscrypt {
            c.execute("UPDATE volumes SET encrypted = 1, encryption_kind = 'software' WHERE id = ?1", [volume_id])?;
        }
        Ok(())
    }

    /// Nombre que identifica el volumen al confirmar una reparación.
    fn confirm_name(&self, volume_id: i64) -> CoreResult<String> {
        let name: Option<String> =
            self.db().conn().query_row("SELECT name FROM volumes WHERE id = ?1", [volume_id], |r| r.get(0))?;
        Ok(name.unwrap_or_else(|| format!("volumen {volume_id}")))
    }

    pub(crate) fn encryption_layer(&self, volume_id: i64) -> CoreResult<Option<EncryptionLayerDto>> {
        let unlocked = self.unlocked_layer(volume_id).is_some();
        let confirm_name = self.confirm_name(volume_id)?;
        Ok(self
            .db()
            .conn()
            .query_row(
                "SELECT id, scheme, cipher, header_ok, backup_headers_ok, protectors_json, detected_at, uuid, label,
                        keyslots, data_offset, copies_json
                 FROM encryption_layers WHERE volume_id = ?1 ORDER BY id DESC LIMIT 1",
                [volume_id],
                |r| {
                    Ok(EncryptionLayerDto {
                        id: r.get(0)?,
                        volume_id,
                        scheme: r.get(1)?,
                        cipher: r.get(2)?,
                        header_ok: r.get(3)?,
                        backup_headers_ok: r.get(4)?,
                        protectors: serde_json::from_str(&r.get::<_, String>(5)?).unwrap_or_default(),
                        detected_at: r.get(6)?,
                        uuid: r.get(7)?,
                        label: r.get(8)?,
                        keyslots: r.get(9)?,
                        data_offset: r.get(10)?,
                        copies: serde_json::from_str(&r.get::<_, String>(11)?).unwrap_or_default(),
                        unlocked,
                        repairable: false,
                        confirm_name: confirm_name.clone(),
                    })
                },
            )
            .optional()?)
    }

    /// Vuelve a leer la cabecera del dispositivo y actualiza su estado.
    fn refresh_layer(&self, volume_id: i64) -> CoreResult<(Layer, EncryptionLayerDto)> {
        let loc = self.location(volume_id)?;
        let part = PartView::open(&loc)?;
        let layer = detect(&part)
            .map_err(crypto_err)?
            .ok_or_else(|| CoreError::Invalid("ya no se encuentra ninguna cabecera de cifrado válida".into()))?;
        self.store_layer(volume_id, &layer.info())?;
        let mut dto = self.encryption_layer(volume_id)?.expect("recién guardada");
        dto.repairable = layer.repair_writes().is_some();
        Ok((layer, dto))
    }

    /// Desbloquea un volumen cifrado y averigua qué sistema de archivos contiene.
    pub fn unlock_volume(&self, volume_id: i64, secret: Secret) -> CoreResult<super::dto::VolumeDto> {
        let loc = self.location(volume_id)?;
        let part = PartView::open(&loc)?;
        let layer = detect(&part)
            .map_err(crypto_err)?
            .ok_or_else(|| CoreError::Invalid("este volumen no tiene una cabecera de cifrado reconocible".into()))?;
        let unlocked = layer.unlock(&part, &secret).map_err(crypto_err)?;
        drop(secret);
        self.store_layer(volume_id, &layer.info())?;
        let plain = unlocked.device(&part);
        if let Some(vol) = Volume::open(&plain)? {
            let vh = &vol.vh;
            self.db().conn().execute(
                "UPDATE volumes SET fs_type = ?1, name = COALESCE(?2, name), block_size = ?3, total_blocks = ?4,
                    free_blocks = ?5, file_count = ?6, folder_count = ?7, case_sensitive = ?8, journaled = ?9,
                    journal_state = CASE WHEN ?9 THEN 'clean' ELSE 'none' END
                 WHERE id = ?10",
                params![
                    if vh.is_hfsx() { "hfsx" } else { "hfsplus" },
                    volume_name(&vol),
                    vh.block_size,
                    vh.total_blocks as i64,
                    vh.free_blocks as i64,
                    vh.file_count,
                    vh.folder_count,
                    vh.is_hfsx(),
                    vh.is_journaled(),
                    volume_id
                ],
            )?;
        } else if let Some(fs) = super::probe::identify(&plain)? {
            self.db().conn().execute("UPDATE volumes SET fs_type = ?1 WHERE id = ?2", params![fs, volume_id])?;
        }
        self.unlocked.lock().expect("claves en memoria").insert(volume_id, unlocked);
        self.plans.lock().expect("caché de planes").clear();
        self.get_volume(volume_id)
    }

    /// Olvida la clave de un volumen (se borra de memoria).
    pub fn lock_volume(&self, volume_id: i64) -> CoreResult<super::dto::VolumeDto> {
        self.unlocked.lock().expect("claves en memoria").remove(&volume_id);
        self.plans.lock().expect("caché de planes").clear();
        self.get_volume(volume_id)
    }

    /// Capas de cifrado de todos los volúmenes, con el estado actual de sus cabeceras.
    pub fn encryption_layers(&self) -> CoreResult<Vec<EncryptionLayerDto>> {
        let ids: Vec<i64> = {
            let c = self.db().conn();
            let mut st = c.prepare("SELECT id FROM volumes WHERE encrypted = 1 ORDER BY id")?;
            let rows = st.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
            rows
        };
        let mut out = Vec::new();
        for id in ids {
            match self.refresh_layer(id) {
                Ok((_, dto)) => out.push(dto),
                Err(e) => {
                    // Origen desconectado o cabeceras ilegibles: se muestra lo último conocido.
                    if let Some(mut dto) = self.encryption_layer(id)? {
                        dto.header_ok = false;
                        dto.copies.iter_mut().for_each(|c| {
                            c.ok = false;
                            c.detail = Some(e.to_string());
                        });
                        out.push(dto);
                    }
                }
            }
        }
        Ok(out)
    }

    /// Guarda una copia de seguridad de la cabecera (y del área de keyslots) en un
    /// archivo nuevo. Solo lee el origen.
    pub fn backup_encryption_header(&self, volume_id: i64, out: &Path) -> CoreResult<String> {
        if out.exists() {
            return Err(CoreError::Invalid(format!("{} ya existe; elige otro nombre", out.display())));
        }
        let loc = self.location(volume_id)?;
        let part = PartView::open(&loc)?;
        let layer = detect(&part)
            .map_err(crypto_err)?
            .ok_or_else(|| CoreError::Invalid("no hay cabecera de cifrado".into()))?;
        let end = match &layer {
            Layer::Luks(h) => h.metadata_end.min(h.segment.offset).min(part.len()),
            Layer::Bitlocker(_) => {
                return Err(CoreError::Invalid(
                    "BitLocker guarda tres copias de sus metadatos repartidas por el disco: lo importante es conservar la clave de recuperación de 48 dígitos".into(),
                ))
            }
            Layer::CoreStorage(_) => {
                return Err(CoreError::Invalid("la copia de seguridad de Core Storage aún no está disponible".into()))
            }
        };
        let bytes = part.read_vec(0, end as usize)?;
        std::fs::write(out, &bytes)?;
        Ok(out.display().to_string())
    }

    /// Repara la cabecera de cifrado: desde la otra copia del propio volumen o desde un
    /// archivo de copia de seguridad. Usa la misma escritura transaccional que la
    /// reparación directa (copia de deshacer y orden seguro).
    pub fn repair_encryption_header(
        &self,
        volume_id: i64,
        backup: Option<&Path>,
        confirm: &str,
        progress: &mut dyn Progress,
    ) -> CoreResult<HeaderRepairDto> {
        let expected = self.confirm_name(volume_id)?;
        if confirm.trim() != expected.trim() {
            return Err(CoreError::Invalid(format!(
                "para confirmar escribe exactamente el nombre del volumen: «{expected}»"
            )));
        }
        let loc = self.location(volume_id)?;
        let part = PartView::open(&loc)?;
        progress.phase("Leyendo las cabeceras");
        let writes: Vec<(u64, Vec<u8>)> = match backup {
            None => {
                let layer = detect(&part).map_err(crypto_err)?.ok_or_else(|| {
                    CoreError::Invalid(
                        "no queda ninguna copia buena de la cabecera; restaura una copia de seguridad".into(),
                    )
                })?;
                layer
                    .repair_writes()
                    .ok_or_else(|| CoreError::Invalid("no hay ninguna copia dañada que reparar".into()))?
            }
            Some(path) => {
                let bytes = std::fs::read(path)?;
                let hdr = luks::inspect_backup(&bytes).map_err(crypto_err)?;
                // Si el volumen aún tiene una cabecera legible, debe ser el mismo.
                if let Ok(Some(Layer::Luks(current))) = detect(&part) {
                    if current.uuid != hdr.uuid {
                        return Err(CoreError::Invalid(format!(
                            "la copia de seguridad es de otro volumen (UUID {} y el volumen tiene {})",
                            hdr.uuid, current.uuid
                        )));
                    }
                }
                // Nunca se escribe sobre los datos cifrados.
                let n = (bytes.len() as u64).min(hdr.segment.offset).min(part.len()) as usize;
                vec![(0, bytes[..n].to_vec())]
            }
        };
        let a = assess(Path::new(&loc.path));
        if !a.mounted_at.is_empty() {
            return Err(CoreError::Invalid(format!(
                "el volumen está montado en {}; desmóntalo antes",
                a.mounted_at.join(", ")
            )));
        }
        drop(part);
        let plan = RebuildPlan {
            writes: writes
                .into_iter()
                .map(|(offset, data)| BlockWrite {
                    offset,
                    data,
                    phase: WritePhase::Commit,
                    label: "Cabecera de cifrado".into(),
                })
                .collect(),
            ..Default::default()
        };
        let bytes: usize = plan.writes.iter().map(|w| w.data.len()).sum();
        let undo_dir = self.undo_dir()?;
        std::fs::create_dir_all(&undo_dir)?;
        let stamp = chrono::Utc::now().format("%Y%m%d-%H%M%S%.3f");
        let undo = undo_dir.join(format!("blocksmith-cabecera-v{volume_id}-{stamp}.undo"));
        let target = Path::new(&loc.path);
        let target_len = open_image(target)?.len();
        let job = Job::from_plan(&plan, &loc.path, target_len, loc.offset, loc.length, &expected);
        progress.phase("Escribiendo la cabecera");
        if a.writable && !*self.force_helper.lock().expect("modo helper") {
            let mut dest = FileTarget::open(target)?;
            let planned = job
                .decode()
                .map_err(CoreError::Invalid)?
                .into_iter()
                .map(|(o, phase, label, data)| PlannedWrite { offset: loc.offset + o, data, phase, label })
                .collect();
            let meta = TxMeta {
                target: loc.path.clone(),
                target_len,
                base_offset: loc.offset,
                volume_len: loc.length,
                created_at: now(),
                plan_sha256: job.plan_sha256.clone(),
                label: expected.clone(),
                first_commit: None,
            };
            let mut tx = prepare(&dest, planned, &undo, meta)?;
            apply(&mut tx, &mut dest, &mut ())?;
        } else {
            let job_dir = self.data_dir.join("jobs");
            std::fs::create_dir_all(&job_dir)?;
            let job_path = job_dir.join(format!("cabecera-{volume_id}.json"));
            let raw = serde_json::to_vec(&job).map_err(|e| CoreError::Invalid(e.to_string()))?;
            std::fs::write(&job_path, &raw)?;
            let args = vec![
                "apply".into(),
                "--target".into(),
                loc.path.clone(),
                "--job".into(),
                job_path.display().to_string(),
                "--job-sha256".into(),
                sha256_hex(&raw),
                "--undo".into(),
                undo.display().to_string(),
            ];
            let ev = super::repair::run_helper(&args, progress);
            let _ = std::fs::remove_file(&job_path);
            if let HelperEvent::Error { message, .. } = ev? {
                return Err(CoreError::Invalid(message));
            }
        }
        progress.phase("Comprobando la cabecera reparada");
        let (_, layer) = self.refresh_layer(volume_id)?;
        Ok(HeaderRepairDto { layer, bytes_written: bytes as i64, undo_log_path: undo.display().to_string() })
    }
}
