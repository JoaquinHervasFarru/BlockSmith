//! NTFS: sector de arranque, MFT con sus fixups, atributos y runlists, índices `$I30`,
//! archivos comprimidos (LZNT1) y lectura de carpetas y archivos.

pub mod attributes;
pub mod boot_sector;
pub mod check;
pub mod index_i30;
pub mod lznt1;
pub mod mft;
pub mod rebuild;
pub mod recover;
pub mod runlist;
pub mod volume;
pub mod write;

pub use volume::Ntfs;
