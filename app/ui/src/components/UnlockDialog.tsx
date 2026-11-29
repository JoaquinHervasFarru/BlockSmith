import { Eye, EyeOff, FileKey, KeyRound, LockOpen } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { backend } from "../api";
import { MOCK_PASSWORD } from "../api/mock";
import { schemeLabel } from "../lib/labels";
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
  const [mode, setMode] = useState<"password" | "keyfile">("password");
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

  const ready = mode === "password" ? password.length > 0 : keyFile !== null;
  const submit = async () => {
    if (!ready || busy) return;
    setBusy(true);
    setError(null);
    try {
      const v = await backend.unlockVolume(volumeId, mode === "password" ? { password } : { keyFile: keyFile! });
      setPassword("");
      onUnlocked(v);
    } catch (e) {
      // Tras un intento fallido se vacía el campo, como en los diálogos del sistema.
      setPassword("");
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
        <div className="segmented" role="group" aria-label="Tipo de secreto">
          <button type="button" aria-pressed={mode === "password"} onClick={() => setMode("password")}>
            <KeyRound aria-hidden /> Contraseña
          </button>
          <button type="button" aria-pressed={mode === "keyfile"} onClick={() => setMode("keyfile")}>
            <FileKey aria-hidden /> Archivo de clave
          </button>
        </div>
        {mode === "password" ? (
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
          <p className="subtle">Modo demostración: la contraseña es «{MOCK_PASSWORD}» y vale cualquier archivo terminado en .key.</p>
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
