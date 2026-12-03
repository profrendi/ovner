//! Format pesan yang ditandatangani untuk satu update Ovner.
//!
//! Satu-satunya sumber format ini: dipakai `ovner.exe` untuk memverifikasi (lihat `update.rs`)
//! dan `examples/sign_update.rs` untuk menandatangani di CI, supaya keduanya tidak bisa berbeda.
//! Berkas ini sengaja tanpa dependensi agar bisa disertakan lewat `#[path]`.

/// Pesan yang ditandatangani: `"ovner-update\n{versi}\n{build}\n{sha256 huruf kecil}"`.
pub fn signed_message(version: &str, build: u64, sha256: &str) -> String {
    format!("ovner-update\n{version}\n{build}\n{}", sha256.trim().to_ascii_lowercase())
}
