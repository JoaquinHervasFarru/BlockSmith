//! Vista de un dispositivo con algunos rangos sustituidos en memoria: permite analizar
//! «cómo quedaría» un volumen (p. ej. con su journal aplicado) sin escribir nada.

use std::collections::BTreeMap;

use crate::{check_bounds, BlockDevice, IoResult};

pub struct Overlay<'a> {
    inner: &'a dyn BlockDevice,
    /// offset → bytes; los rangos no se solapan.
    patches: BTreeMap<u64, Vec<u8>>,
}

impl<'a> Overlay<'a> {
    /// `patches` no deben solaparse; los que salgan del dispositivo se recortan.
    pub fn new(inner: &'a dyn BlockDevice, patches: impl IntoIterator<Item = (u64, Vec<u8>)>) -> Self {
        let len = inner.len();
        let patches = patches
            .into_iter()
            .filter(|(o, d)| *o < len && !d.is_empty())
            .map(|(o, mut d)| {
                d.truncate((len - o).min(d.len() as u64) as usize);
                (o, d)
            })
            .collect();
        Self { inner, patches }
    }
}

impl BlockDevice for Overlay<'_> {
    fn len(&self) -> u64 {
        self.inner.len()
    }
    fn sector_size(&self) -> u32 {
        self.inner.sector_size()
    }
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> IoResult<()> {
        check_bounds(self.len(), offset, buf.len())?;
        self.inner.read_exact_at(offset, buf)?;
        let end = offset + buf.len() as u64;
        // El último parche que empieza antes del rango puede solaparlo; los demás, dentro.
        let first = self.patches.range(..=offset).next_back().map(|(o, _)| *o).unwrap_or(offset);
        for (&o, d) in self.patches.range(first..end) {
            let (ps, pe) = (o.max(offset), (o + d.len() as u64).min(end));
            if ps < pe {
                buf[(ps - offset) as usize..(pe - offset) as usize]
                    .copy_from_slice(&d[(ps - o) as usize..(pe - o) as usize]);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MemoryDevice;

    #[test]
    fn patches_cover_partial_and_spanning_reads() {
        let dev = MemoryDevice::new(vec![0u8; 64]);
        let o = Overlay::new(&dev, [(4, vec![1; 4]), (10, vec![2; 2]), (62, vec![3; 8])]);
        assert_eq!(o.read_vec(0, 16).unwrap(), [0, 0, 0, 0, 1, 1, 1, 1, 0, 0, 2, 2, 0, 0, 0, 0]);
        assert_eq!(o.read_vec(6, 5).unwrap(), [1, 1, 0, 0, 2]);
        assert_eq!(o.read_vec(60, 4).unwrap(), [0, 0, 3, 3]);
        assert!(o.read_vec(62, 4).is_err());
    }
}
