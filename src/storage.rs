//! Persistence adapters: the SQLite history database, the image files, and the
//! encryption that protects both at rest.

pub(crate) mod crypto;
pub(crate) mod image_store;
pub(crate) mod key_store;
pub(crate) mod sqlite_store;
