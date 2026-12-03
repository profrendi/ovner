//! Tanda tangan update Ovner (Ed25519). Pengganti `tools/sign_update.py`, dijalankan CI:
//!
//!     cargo run --quiet --example sign_update -- <versi> <build> <sha256>
//!
//! Kunci privat (seed 32 byte, base64) dibaca dari variabel lingkungan `OVNER_SIGN_KEY`
//! (secret GitHub). Mencetak tanda tangan base64 ke stdout.
//! - Kunci tidak diatur: mencetak baris kosong, kode keluar 0 (build fork/PR tanpa secret).
//! - Kunci diatur tetapi rusak, atau argumen salah: pesan ke stderr, kode keluar 1/2.
//!   Ini disengaja: rilis tanpa tanda tangan akan ditolak Ovner yang pernah menerima update
//!   bertanda tangan, jadi lebih baik CI gagal daripada diam-diam merilis update yang tak terpasang.

#[path = "../src/updsig.rs"]
mod updsig;

use std::process::ExitCode;

use base64::prelude::{Engine as _, BASE64_STANDARD};
use ed25519_dalek::{Signer as _, SigningKey};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [version, build, sha256] = args.as_slice() else {
        eprintln!("pakai: sign_update <versi> <build> <sha256>");
        return ExitCode::from(2);
    };
    let Ok(build) = build.trim().parse::<u64>() else {
        eprintln!("build harus bilangan bulat, didapat {build:?}");
        return ExitCode::from(2);
    };
    let sha256 = sha256.trim();
    if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        eprintln!("sha256 harus 64 karakter heksadesimal, didapat {sha256:?}");
        return ExitCode::from(2);
    }

    let seed = std::env::var("OVNER_SIGN_KEY").unwrap_or_default();
    let seed = seed.trim();
    if seed.is_empty() {
        println!();
        return ExitCode::SUCCESS;
    }
    let Some(seed) = BASE64_STANDARD.decode(seed).ok().and_then(|b| <[u8; 32]>::try_from(b).ok()) else {
        eprintln!("OVNER_SIGN_KEY bukan seed Ed25519 32 byte dalam base64");
        return ExitCode::from(1);
    };

    let key = SigningKey::from_bytes(&seed);
    let sig = key.sign(updsig::signed_message(version, build, sha256).as_bytes());
    println!("{}", BASE64_STANDARD.encode(sig.to_bytes()));
    ExitCode::SUCCESS
}
