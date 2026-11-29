import { ArrowLeft, CircleCheck, CircleX, FileSearch, KeyRound, Lock, LockOpen, Play } from "lucide-react";
import { useState } from "react";
import { Link, useParams } from "react-router-dom";
import { backend } from "../api";
import { CapabilityChips, EncryptionBadge, FsBadge, SeverityCountBadges } from "../components/Badges";
import { UnlockDialog } from "../components/UnlockDialog";
import { ErrorCallout, Loading } from "../components/Feedback";
import { formatBytes, formatDate, formatNumber } from "../lib/format";
import { fsName, schemeLabel, sessionStatusLabel } from "../lib/labels";
import { errorText, useAsync } from "../lib/useAsync";
import { useStartJob } from "../lib/useStartJob";

export function VolumeDetail() {
  const id = Number(useParams().id);
  const vol = useAsync(() => backend.getVolume(id), [id]);
  const job = useStartJob();
  const [unlocking, setUnlocking] = useState(false);
  const [lockError, setLockError] = useState<string | null>(null);
  if (vol.error) return <ErrorCallout message={vol.error} />;
  if (!vol.data) return <Loading />;
  const v = vol.data;
  const enc = v.encryption;
  const locked = v.encrypted && !!enc && !enc.unlocked;
  const lock = async () => {
    try {
      await backend.lockVolume(v.id);
      vol.reload();
    } catch (e) {
      setLockError(errorText(e));
    }
  };
  const caps = v.capabilities;
  const rows: [string, string][] = [
    ["Sistema de archivos", `${fsName(v.fsType)}${v.caseSensitive ? " (distingue mayúsculas)" : ""}`],
    ["Tamaño", v.totalBlocks ? formatBytes(v.totalBlocks * v.blockSize) : "—"],
    ["Espacio libre", v.totalBlocks ? formatBytes(v.freeBlocks * v.blockSize) : "—"],
    ["Tamaño de bloque", v.blockSize ? `${formatNumber(v.blockSize)} B` : "—"],
    ["Archivos", v.fileCount != null ? formatNumber(v.fileCount) : "—"],
    ["Carpetas", v.folderCount != null ? formatNumber(v.folderCount) : "—"],
    ["Journal", v.journaled ? (v.journalState === "pending" ? "Con transacciones pendientes" : "Activo") : "No"],
    ["Posición en la imagen", `${formatBytes(v.offsetBytes)}${v.partitionIndex != null ? ` · partición ${v.partitionIndex}` : ""}`],
  ];
  return (
    <>
      <Link to="/" className="back-link"><ArrowLeft aria-hidden /> Imágenes</Link>
      <div className="page-header">
        <div>
          <div className="row"><h1>{v.name ?? (enc ? "Volumen cifrado" : "Volumen sin nombre")}</h1><FsBadge fs={v.fsType} /><EncryptionBadge layer={enc} /></div>
          <p>{locked
            ? "Este volumen está cifrado. Desbloquéalo para leer su contenido; BlockSmith trabaja sobre la vista descifrada y no toca la cabecera de cifrado."
            : "Lectura de la cabecera del volumen. El análisis completo recorre el directorio sin modificar nada."}</p>
        </div>
        {locked ? (
          <button className="btn btn--primary" onClick={() => setUnlocking(true)}><KeyRound aria-hidden /> Desbloquear…</button>
        ) : (
          <button className="btn btn--primary" disabled={caps.scan !== "yes" || job.starting}
            onClick={() => job.start("scan", () => backend.startScan(v.id), { volumeId: v.id })}>
            <Play aria-hidden /> {job.starting ? "Iniciando…" : "Analizar volumen"}
          </button>
        )}
      </div>
      {unlocking && enc && (
        <UnlockDialog volumeId={v.id} layer={enc} onCancel={() => setUnlocking(false)}
          onUnlocked={() => { setUnlocking(false); vol.reload(); }} />
      )}
      {lockError && <ErrorCallout message={lockError} />}
      {job.error && <ErrorCallout title="No se pudo iniciar el análisis" message={job.error} />}
      {v.journalState === "pending" && (
        <ErrorCallout title="Journal con transacciones pendientes"
          message="Monta el volumen una vez en macOS para que se apliquen antes de reconstruirlo; el análisis puede mostrar problemas que desaparecerían al aplicarlas." />
      )}

      {enc?.scheme === "fscrypt" && (
        <p className="callout callout--info">
          <Lock aria-hidden /> Este ext4 tiene carpetas cifradas con fscrypt. Los metadatos del volumen están en claro, así que se
          puede verificar sin la clave; el contenido y los nombres de esas carpetas siguen cifrados.
        </p>
      )}
      {enc && enc.scheme !== "fscrypt" && (
        <section className="card">
          <div className="card__header">
            <h3>Cifrado · {schemeLabel[enc.scheme]}</h3>
            {enc.unlocked && <button className="btn btn--secondary btn--sm" onClick={lock}><Lock aria-hidden /> Bloquear</button>}
          </div>
          <div className="card__body split">
            <dl className="kv">
              <div><dt>Estado</dt><dd>{enc.unlocked ? <><LockOpen aria-hidden className="inline-icon" /> Desbloqueado en esta sesión</> : "Bloqueado"}</dd></div>
              <div><dt>Cifrado</dt><dd className="mono">{enc.cipher ?? "—"}</dd></div>
              <div><dt>{enc.scheme === "bitlocker" ? "Protectores" : "Keyslots activos"}</dt><dd>{enc.keyslots}</dd></div>
              {enc.scheme !== "bitlocker" && <div><dt>Datos desde</dt><dd>{formatBytes(enc.dataOffset)}</dd></div>}
              {enc.label && <div><dt>Descripción</dt><dd>{enc.label}</dd></div>}
              {enc.uuid && <div><dt>UUID</dt><dd className="mono">{enc.uuid}</dd></div>}
            </dl>
            <div className="stack">
              <div className="header-copies">
                {enc.copies.map((c) => (
                  <div key={c.offset} className={"header-copy " + (c.ok ? "header-copy--ok" : "header-copy--bad")}>
                    {c.ok ? <CircleCheck aria-hidden /> : <CircleX aria-hidden />}
                    <span className="grow"><strong>{c.label}</strong>{c.detail && <span className="subtle"> · {c.detail}</span>}</span>
                  </div>
                ))}
              </div>
              {enc.copies.some((c) => !c.ok) && (
                <div><Link to="/cifrado" className="btn btn--secondary btn--sm">Revisar y reparar la cabecera</Link></div>
              )}
            </div>
          </div>
        </section>
      )}

      <div className="split">
        <section className="card">
          <div className="card__header"><h3>Cabecera del volumen</h3></div>
          {locked ? (
            <p className="card__body muted">Se mostrará al desbloquear el volumen.</p>
          ) : (
            <dl className="kv">
              {rows.map(([k, val]) => (<div key={k}><dt>{k}</dt><dd>{val}</dd></div>))}
            </dl>
          )}
        </section>
        <section className="card">
          <div className="card__header"><h3>Qué se puede hacer</h3></div>
          <div className="card__body stack">
            <CapabilityChips caps={caps} />
            {caps.note && <p className="muted">{caps.note}</p>}
            {v.lastSession && (
              <Link to={`/sesion/${v.lastSession.id}`} className="list__row card--inset">
                <FileSearch aria-hidden />
                <span className="grow">
                  <strong>Último análisis</strong>
                  <span className="subtle"> · {formatDate(v.lastSession.startedAt)} · {sessionStatusLabel[v.lastSession.status] ?? v.lastSession.status}</span>
                </span>
                <SeverityCountBadges counts={v.lastSession.counts} />
              </Link>
            )}
          </div>
        </section>
      </div>
    </>
  );
}
