import { CircleCheck, CircleX, FileUp, KeyRound, Save, ShieldCheck, Wrench } from "lucide-react";
import { useState } from "react";
import { Link, useSearchParams } from "react-router-dom";
import { backend } from "../api";
import { EncryptionBadge } from "../components/Badges";
import { ErrorCallout, Loading } from "../components/Feedback";
import { formatBytes } from "../lib/format";
import { schemeLabel } from "../lib/labels";
import { errorText, useAsync } from "../lib/useAsync";
import { useStartJob } from "../lib/useStartJob";
import { useJobs } from "../store/jobs";
import type { EncryptionLayerDto, HeaderRepairDto } from "../types/api";

/** Vista 16: estado de las copias de la cabecera de cifrado, copia de seguridad y reparación. */
export function EncryptionHeadersView() {
  const layers = useAsync(() => backend.listEncryptionLayers(), []);
  const [params] = useSearchParams();
  const jobId = Number(params.get("trabajo") ?? NaN);
  const repaired = useJobs((s) => (Number.isFinite(jobId) ? (s.jobs[jobId]?.result as unknown as HeaderRepairDto | undefined) : undefined));

  return (
    <>
      <div className="page-header">
        <div>
          <h1>Cabeceras de cifrado</h1>
          <p>
            La cabecera guarda cómo se protege la clave del volumen. Si se daña, el volumen deja de poder desbloquearse
            aunque los datos sigan intactos. LUKS2 guarda dos copias; LUKS1, una sola, por eso conviene tener una copia de seguridad.
          </p>
        </div>
      </div>
      {repaired && (
        <section className="card card--pad result-card result-card--ok">
          <ShieldCheck aria-hidden />
          <div className="grow stack">
            <h2>Cabecera reparada</h2>
            <p className="subtle">{formatBytes(repaired.bytesWritten)} escritos. Copia de deshacer: <span className="mono">{repaired.undoLogPath}</span></p>
          </div>
        </section>
      )}
      {layers.error && <ErrorCallout message={layers.error} />}
      {!layers.data && !layers.error && <Loading />}
      {layers.data?.length === 0 && (
        <section className="card card--pad empty-state">
          <KeyRound aria-hidden />
          <p>No hay volúmenes cifrados entre las imágenes abiertas.</p>
          <Link to="/" className="btn btn--secondary btn--sm">Abrir una imagen</Link>
        </section>
      )}
      {layers.data?.map((l) => <LayerCard key={l.volumeId} layer={l} onChanged={layers.reload} />)}
    </>
  );
}

function LayerCard({ layer: l, onChanged }: { layer: EncryptionLayerDto; onChanged: () => void }) {
  const job = useStartJob();
  const [mode, setMode] = useState<null | { backup: string | null }>(null);
  const [confirm, setConfirm] = useState("");
  const [note, setNote] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const damaged = l.copies.some((c) => !c.ok);
  const allLost = l.copies.every((c) => !c.ok);
  const isBitlocker = l.scheme === "bitlocker";

  const saveBackup = async () => {
    setError(null);
    try {
      const suggested = `cabecera-${l.scheme}-${l.uuid ?? l.volumeId}.bak`;
      const out = await backend.pickSavePath(suggested);
      if (!out) return;
      const path = await backend.backupEncryptionHeader(l.volumeId, out);
      setNote(`Copia de seguridad guardada en ${path}. Guárdala fuera de este disco.`);
    } catch (e) {
      setError(errorText(e));
    }
  };

  const chooseBackup = async () => {
    setError(null);
    try {
      const p = await backend.pickFile("Copia de seguridad de la cabecera");
      if (p) {
        setMode({ backup: p });
        setConfirm("");
      }
    } catch (e) {
      setError(errorText(e));
    }
  };

  const run = () => {
    if (!mode) return;
    void job.start("header_repair", () => backend.startHeaderRepair(l.volumeId, mode.backup, confirm), { volumeId: l.volumeId });
    onChanged();
  };

  return (
    <section className="card">
      <div className="card__header">
        <h3>
          <Link to={`/volumen/${l.volumeId}`}>{l.confirmName}</Link>
        </h3>
        <EncryptionBadge layer={l} />
      </div>
      <div className="card__body stack">
        <dl className="kv">
          <div><dt>Esquema</dt><dd>{schemeLabel[l.scheme]}</dd></div>
          <div><dt>Cifrado</dt><dd className="mono">{l.cipher ?? "—"}</dd></div>
          {l.uuid && <div><dt>UUID</dt><dd className="mono">{l.uuid}</dd></div>}
          <div><dt>{l.scheme === "bitlocker" ? "Protectores" : "Keyslots activos"}</dt><dd>{l.keyslots}</dd></div>
        </dl>
        <div className="header-copies" aria-label="Copias de la cabecera">
          {l.copies.map((c) => (
            <div key={c.offset} className={"header-copy " + (c.ok ? "header-copy--ok" : "header-copy--bad")}>
              {c.ok ? <CircleCheck aria-hidden /> : <CircleX aria-hidden />}
              <span className="grow">
                <strong>{c.label}</strong> <span className="subtle mono">· offset {c.offset}</span>
                {c.detail && <span className="subtle"> · {c.detail}</span>}
              </span>
              <span className={"badge " + (c.ok ? "badge--ok" : "badge--crit")}>{c.ok ? "Correcta" : "Dañada"}</span>
            </div>
          ))}
        </div>
        {damaged && !allLost && l.repairable && (
          <p className="callout callout--warn">Una copia está dañada y la otra es válida: se puede reparar sin perder nada.</p>
        )}
        {allLost && (
          <p className="callout callout--warn">No queda ninguna copia válida en el disco. Solo se puede recuperar con una copia de seguridad de la cabecera.</p>
        )}
        {isBitlocker && (
          <p className="subtle">BitLocker guarda tres copias de sus metadatos repartidas por el disco. Lo que de verdad protege el acceso es conservar la clave de recuperación de 48 dígitos.</p>
        )}
        <div className="row row--wrap">
          {!isBitlocker && (
            <button className="btn btn--secondary" onClick={saveBackup} disabled={allLost}><Save aria-hidden /> Guardar copia de seguridad…</button>
          )}
          {l.repairable && (
            <button className="btn btn--write" onClick={() => { setMode({ backup: null }); setConfirm(""); }}>
              <Wrench aria-hidden /> Reparar con la otra copia
            </button>
          )}
          {!isBitlocker && (
            <button className="btn btn--secondary" onClick={chooseBackup}><FileUp aria-hidden /> Restaurar desde copia de seguridad…</button>
          )}
        </div>
        {mode && (
          <div className="card card--inset stack">
            <p>
              {mode.backup
                ? <>Se escribirá la cabecera de <span className="mono">{mode.backup}</span> al principio del volumen. Antes se comprueba que la copia es de este mismo volumen y nunca se escribe sobre los datos cifrados.</>
                : <>Se reconstruirá la copia dañada a partir de la buena.</>}
              {" "}Se guarda una copia de deshacer antes de escribir.
            </p>
            <label className="field">
              <span>Escribe el nombre del volumen para confirmar: <strong className="mono">{l.confirmName}</strong></span>
              <input className="input mono" value={confirm} onChange={(e) => setConfirm(e.target.value)} autoComplete="off"
                spellCheck={false} aria-label="Nombre del volumen para confirmar" />
            </label>
            <div className="row">
              <button className="btn btn--secondary" onClick={() => setMode(null)}>Cancelar</button>
              <button className="btn btn--write" disabled={confirm.trim() !== l.confirmName || job.starting} onClick={run}>
                <Wrench aria-hidden /> {job.starting ? "Iniciando…" : "Reparar la cabecera"}
              </button>
            </div>
          </div>
        )}
        {note && <p className="subtle" role="status">{note}</p>}
        {(error || job.error) && <ErrorCallout message={error ?? job.error ?? ""} />}
      </div>
    </section>
  );
}
