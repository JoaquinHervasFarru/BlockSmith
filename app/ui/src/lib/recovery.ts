/**
 * Validación de una clave de recuperación de BitLocker: 8 grupos de 6 dígitos, cada uno
 * múltiplo de 11 y menor que 720 896. Devuelve el índice (0–7) del primer grupo con un
 * error de tecleo, `null` si es válida, o -1 si aún no tiene los 8 grupos.
 */
export function recoveryKeyError(input: string): number | null {
  const groups = input.trim().split("-").map((g) => g.trim());
  for (let i = 0; i < Math.min(groups.length, 8); i++) {
    const g = groups[i]!;
    if (i < groups.length - 1 || g.length === 6) {
      const n = Number(g);
      if (!/^\d{6}$/.test(g) || n % 11 !== 0 || n >= 720_896) return i;
    }
  }
  if (groups.length !== 8 || groups[7]!.length !== 6) return -1;
  return null;
}

/** Inserta los guiones mientras se escribe: 123456123456… → 123456-123456-… */
export function formatRecoveryKey(input: string): string {
  const digits = input.replace(/\D/g, "").slice(0, 48);
  return (digits.match(/.{1,6}/g) ?? []).join("-");
}
