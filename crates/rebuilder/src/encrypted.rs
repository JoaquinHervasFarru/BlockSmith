//! Planes sobre volúmenes cifrados: el sistema de archivos se reconstruye sobre la
//! vista descifrada y las escrituras se convierten en el texto cifrado equivalente,
//! así que la cabecera de cifrado y la clave del volumen no cambian.

use blocksmith_crypto_layers::{CryptoError, UnlockedLayer};
use blocksmith_fs_core::{BlockWrite, RebuildPlan};
use blocksmith_io::BlockDevice;

/// Devuelve el plan equivalente sobre el dispositivo cifrado `encrypted` (el que
/// contiene la cabecera). Los offsets pasan a ser relativos a ese dispositivo y cada
/// escritura cubre sectores de cifrado completos; se conservan el orden y las fases.
pub fn encrypt_plan(
    plan: &RebuildPlan,
    layer: &UnlockedLayer,
    encrypted: &dyn BlockDevice,
) -> Result<RebuildPlan, CryptoError> {
    let ordered: Vec<&BlockWrite> = plan.ordered_writes().collect();
    let plain: Vec<(u64, &[u8])> = ordered.iter().map(|w| (w.offset, w.data.as_slice())).collect();
    let cipher = layer.encrypt_writes(encrypted, &plain)?;
    let writes = ordered
        .into_iter()
        .zip(cipher)
        .flat_map(|(w, parts)| {
            parts.into_iter().map(move |(offset, data)| BlockWrite {
                offset,
                data,
                phase: w.phase,
                label: w.label.clone(),
            })
        })
        .collect();
    Ok(RebuildPlan {
        writes,
        diff: plan.diff.clone(),
        nodes_before: plan.nodes_before,
        nodes_after: plan.nodes_after,
        recovered_count: plan.recovered_count,
        lost_count: plan.lost_count,
        experimental: plan.experimental,
        tree_after: plan.tree_after.clone(),
        root_id: plan.root_id,
    })
}
