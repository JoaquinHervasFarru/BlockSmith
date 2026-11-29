//! Capa genérica de cifrado. Cada esquema detecta su cabecera, enumera los
//! protectores disponibles y, al desbloquear, devuelve un dispositivo que
//! descifra de forma transparente para los parsers de sistemas de archivos.
//!
//! Las claves solo viven en memoria ([`Secret`] se borra al soltarse) y nunca
//! se registran ni se guardan.

pub mod aesccm;
pub mod bitlocker;
pub mod cipher;
pub mod corestorage;
pub mod device;
pub mod fscrypt;
pub mod kdf;
pub mod luks;

use blocksmith_io::BlockDevice;
pub use device::{DecryptingDevice, Extent, UnlockedLayer};
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, ZeroizeOnDrop};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SchemeKind {
    Bitlocker,
    Luks1,
    Luks2,
    Corestorage,
    Apfs,
    Fscrypt,
    Veracrypt,
    Hardware,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProtectorKind {
    Tpm,
    Password,
    Recovery,
    Keyfile,
    /// Cifrado suspendido: la clave está en claro en la cabecera.
    #[serde(rename = "clearkey")]
    ClearKey,
}

/// Estado de una copia de la cabecera de cifrado.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HeaderCopy {
    pub label: String,
    /// Offset dentro del dispositivo cifrado.
    pub offset: u64,
    pub ok: bool,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EncryptionInfo {
    pub scheme: SchemeKind,
    pub cipher: String,
    pub header_ok: bool,
    pub backup_headers_ok: bool,
    /// Solo los tipos de protector, nunca sus valores.
    pub protectors: Vec<ProtectorKind>,
    pub uuid: Option<String>,
    pub label: Option<String>,
    /// Keyslots o protectores activos.
    pub keyslots: u32,
    /// Inicio de los datos cifrados dentro del dispositivo.
    pub data_offset: u64,
    pub copies: Vec<HeaderCopy>,
}

/// Secreto introducido por el usuario. Se borra de memoria al soltarse y su
/// `Debug` nunca muestra el contenido.
#[derive(Zeroize, ZeroizeOnDrop)]
pub struct Secret(Vec<u8>);

impl Secret {
    pub fn new(bytes: impl Into<Vec<u8>>) -> Self {
        Self(bytes.into())
    }
    pub fn expose(&self) -> &[u8] {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(***)")
    }
}

#[derive(Debug, thiserror::Error)]
pub enum CryptoError {
    #[error(transparent)]
    Io(#[from] blocksmith_io::IoError),
    #[error("secreto incorrecto")]
    WrongSecret,
    #[error("cabecera de cifrado dañada: {0}")]
    BadHeader(String),
    #[error("no soportado todavía: {0}")]
    Unsupported(&'static str),
}

/// Capa de cifrado detectada al principio de un dispositivo.
#[derive(Debug, Clone)]
pub enum Layer {
    Luks(Box<luks::Header>),
    Bitlocker(Box<bitlocker::Header>),
    /// Solo detección (ver [`corestorage`]).
    CoreStorage(Box<corestorage::Header>),
}

impl Layer {
    pub fn info(&self) -> EncryptionInfo {
        match self {
            Self::Luks(h) => h.info(),
            Self::Bitlocker(h) => h.info(),
            Self::CoreStorage(h) => h.info(),
        }
    }

    /// Desbloquea con un secreto (contraseña o contenido de un archivo de clave).
    pub fn unlock(&self, dev: &dyn BlockDevice, secret: &Secret) -> Result<UnlockedLayer, CryptoError> {
        match self {
            Self::Luks(h) => h.unlock(dev, secret),
            Self::Bitlocker(h) => h.unlock(dev, secret),
            Self::CoreStorage(_) => Err(CryptoError::Unsupported(
                "el desbloqueo de Core Storage (FileVault 2 de macOS 10.7–10.12) aún no está disponible: desbloquéalo en un Mac y crea una imagen del volumen ya descifrado",
            )),
        }
    }

    /// Escrituras que reparan la cabecera a partir de una copia buena del propio
    /// dispositivo, si las hay.
    pub fn repair_writes(&self) -> Option<Vec<(u64, Vec<u8>)>> {
        match self {
            Self::Luks(h) => h.repair_writes(),
            Self::Bitlocker(h) => h.repair_writes(),
            Self::CoreStorage(_) => None,
        }
    }
}

/// Busca una capa de cifrado conocida en el dispositivo (normalmente una partición).
pub fn detect(dev: &dyn BlockDevice) -> Result<Option<Layer>, CryptoError> {
    if let Some(h) = luks::probe(dev)? {
        return Ok(Some(Layer::Luks(Box::new(h))));
    }
    if let Some(h) = bitlocker::probe(dev)? {
        return Ok(Some(Layer::Bitlocker(Box::new(h))));
    }
    Ok(corestorage::probe(dev)?.map(|h| Layer::CoreStorage(Box::new(h))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_debug_is_redacted() {
        assert_eq!(format!("{:?}", Secret::new(*b"hunter2")), "Secret(***)");
    }
}
