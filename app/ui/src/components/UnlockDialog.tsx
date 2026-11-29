import { Eye, EyeOff, FileKey, KeyRound, LifeBuoy, LockOpen } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { backend } from "../api";
import { MOCK_PASSWORD, MOCK_RECOVERY } from "../api/mock";
import { schemeLabel } from "../lib/labels";
import { formatRecoveryKey, recoveryKeyError } from "../lib/recovery";
import { errorText } from "../lib/useAsync";
import type { EncryptionLayerDto, VolumeDto } from "../types/api";

/**
 * Desbloqueo de un volumen cifrado con contraseña o archivo de clave. El secreto solo
 * pasa por este diálogo: se envía una vez al backend, que guarda la clave derivada en
 * memoria, y el campo se vacía al cerrar.
 */
export function UnlockDialog({ volumeId, layer, onUnlocked, onCancel }: {
  volumeId: number;
  layer: EncryptionLayerDto;
  onUnlocked: (v: VolumeDto) => void;
  onCancel: () => void;
}) {
  const bitlocker = layer.scheme === "bitlocker";
  const suspended = layer.protectors.includes("clearkey");
  const [mode, setMode] = useState<"password" | "keyfile" | "recovery">(bitlocker && !layer.protectors.includes("password") ? "recovery" : "password");
  const [recovery, setRecovery] = useState("");
  const [password, setPassword] = useState("");
  const [show, setShow] = useState(false);
  const [keyFile, setKeyFile] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const inputRef = useRef<HTMLInputElement>(null);

  useEffect(() => {
    inputRef.current?.focus();
  }, [mode]);
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => e.key === "Escape" && !busy && onCancel();
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [onCancel, busy]);

  const recoveryError = recoveryKeyError(recovery);
  if (layer.scheme === "corestorage") {
    return (
      <div className="modal" role="dialog" aria-modal="true" aria-labelledby="unlock-title" onClick={onCancel}>
        <div className="modal__panel card card--pad stack" onClick={(e) => e.stopPropagation()}>
          <div className="row"><KeyRound className="confirm__icon" aria-hidden /><h3 id="unlock-title">Core Storage (FileVault 2)</h3></div>
          <p className="muted">
            Es el cifrado de macOS 10.7 a 10.12. BlockSmith lo reconoce, pero aún no puede desbloquearlo. Desbloquéalo en un Mac
            (en Utilidad de Discos) y crea una imagen del volumen ya descifrado para analizarla aquí.
          </p>
          <div className="row confirm__actions"><button className="btn btn--secondary" onClick={onCancel}>Cerrar</button></div>
        </div>
      </div>
    );
  }
  const ready = suspended || (mode === "password" ? password.length > 0 : mode === "recovery" ? recoveryError === null : keyFile !== null);
  const submit = async () => {
    if (!ready || busy) return;
    setBusy(true);
    setError(null);
    try {
      const v = await backend.unlockVolume(
        volumeId,
        suspended ? { password: "" } : mode === "keyfile" ? { keyFile: keyFile! } : { password: mode === "recovery" ? recovery : password },
      );
      setPassword("");
      setRecovery("");
      onUnlocked(v);
    } catch (e) {
      // Tras un intento fallido se vacía el campo, como en los diálogos del sistema.
      setPassword("");
      setRecovery("");
      setError(errorText(e));
      setBusy(false);
      setTimeout(() => inputRef.current?.focus(), 0);
    }
  };

  const chooseKey = async () => {
    try {
      const p = await backend.pickFile("Archivo de clave");
      if (p) setKeyFile(p);
    } catch (e) {
      setError(errorText(e));
    }
  };

  return (
    <div className="modal" role="dialog" aria-modal="true" aria-labelledby="unlock-title" onClick={() => !busy && onCancel()}>
      <form className="modal__panel card card--pad stack" onClick={(e) => e.stopPropagation()}
        onSubmit={(e) => { e.preventDefault(); void submit(); }}>
        <div className="row"><KeyRound className="confirm__icon" aria-hidden /><h3 id="unlock-title">Desbloquear volumen {schemeLabel[layer.scheme]}</h3></div>
        <p className="muted">
          La clave solo se guarda en la memoria de BlockSmith mientras esté abierto. No se escribe en el disco ni en el historial.
        </p>
        {suspended && (
          <p className="callout callout--warn">El cifrado de este volumen está suspendido: su clave está en claro en la cabecera y no hace falta ningún secreto.</p>
        )}
        {!suspended && (
          <div className="segmented" role="group" aria-label="Tipo de secreto">
            <button type="button" aria-pressed={mode === "password"} onClick={() => setMode("password")}>
              <KeyRound aria-hidden /> Contraseña
            </button>
            {bitlocker && (
              <button type="button" aria-pressed={mode === "recovery"} onClick={() => setMode("recovery")}>
                <LifeBuoy aria-hidden /> Clave de recuperación
              </button>
            )}
            <button type="button" aria-pressed={mode === "keyfile"} onClick={() => setMode("keyfile")}>
              <FileKey aria-hidden /> {bitlocker ? "Archivo .BEK" : "Archivo de clave"}
            </button>
          </div>
        )}
        {suspended ? null : mode === "recovery" ? (
          <label className="field">
            <span>Clave de recuperación (48 dígitos)</span>
            <input ref={inputRef} className="input mono" value={recovery} autoComplete="off" spellCheck={false} inputMode="numeric"
              placeholder="000000-000000-000000-000000-000000-000000-000000-000000" aria-label="Clave de recuperación"
              onChange={(e) => setRecovery(formatRecoveryKey(e.target.value))} disabled={busy} />
            {recoveryError !== null && recoveryError >= 0 && (
              <span className="field__error" role="alert">El grupo {recoveryError + 1} no es válido: revisa esos 6 dígitos.</span>
            )}
            <span className="subtle">Windows la muestra al activar BitLocker; también puede estar en la cuenta Microsoft del propietario.</span>
          </label>
        ) : mode === "password" ? (
          <label className="field">
            <span>Contraseña o frase de paso</span>
            <div className="row">
              <input ref={inputRef} className="input grow" type={show ? "text" : "password"} value={password} autoComplete="off"
                spellCheck={false} onChange={(e) => setPassword(e.target.value)} aria-label="Contraseña" disabled={busy} />
              <button type="button" className="btn btn--secondary btn--icon" onClick={() => setShow((s) => !s)}
                aria-label={show ? "Ocultar la contraseña" : "Mostrar la contraseña"}>{show ? <EyeOff aria-hidden /> : <Eye aria-hidden />}</button>
            </div>
          </label>
        ) : (
          <div className="field">
            <span>Archivo de clave</span>
            <div className="row">
              <span className="input grow mono path" aria-live="polite">{keyFile ?? "Ningún archivo elegido"}</span>
              <button type="button" className="btn btn--secondary" onClick={chooseKey} disabled={busy}>Elegir…</button>
            </div>
          </div>
        )}
        {backend.simulated && (
          <p className="subtle">
            Modo demostración: la contraseña es «{MOCK_PASSWORD}»{bitlocker ? <>, la clave de recuperación <span className="mono">{MOCK_RECOVERY}</span></> : null} y vale cualquier archivo terminado en .key o .BEK.
          </p>
        )}
        {error && <p className="field__error" role="alert">{error}</p>}
        <div className="row confirm__actions">
          <button type="button" className="btn btn--secondary" onClick={onCancel} disabled={busy}>Cancelar</button>
          <button type="submit" className="btn btn--primary" disabled={!ready || busy}>
            <LockOpen aria-hidden /> {busy ? "Comprobando…" : "Desbloquear"}
          </button>
        </div>
      </form>
    </div>
  );
}
