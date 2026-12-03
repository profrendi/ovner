//! Update otomatis dari GitHub Releases (seperti Outlook Lite), satu kanal saja: setiap
//! perubahan di main yang lolos uji menjadi rilis `ovner-vX.Y.Z` dengan versi naik otomatis.
//!
//! CI menerbitkan `Ovner-Setup.exe` dan `ovner-latest.json` ({version, url, sha256, build}).
//! Ovner mengunduh exe baru ke sebelah exe lama, memeriksa SHA-256, lalu menukarnya. Exe lama
//! diganti nama menjadi `.old` (diizinkan Windows walau sedang berjalan) dan dihapus pada start
//! berikutnya. Versi baru aktif setelah Ovner dibuka ulang.

use std::path::Path;

use serde::Deserialize;

pub const REPO: &str = "profrendi/ovner";

/// Versi untuk ditampilkan, mis. `0.8.37`.
pub fn display_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

/// Keterangan update yang sudah diunduh ke folder data (instalasi Program Files), ditulis
/// bersama berkas exe-nya supaya saat dipasang dengan izin admin isinya bisa diperiksa lagi.
#[derive(Deserialize, serde::Serialize, Debug)]
struct Staged {
    version: String,
    build: u64,
    sha256: String,
    sig: String,
}

#[derive(Deserialize, Debug)]
struct Latest {
    version: String,
    url: String,
    sha256: String,
    #[serde(default)]
    build: u64,
    /// Tanda tangan Ed25519 (base64) atas [`signed_message`], dibuat CI dengan kunci privat
    /// yang hanya ada di secret GitHub `OVNER_SIGN_KEY`.
    #[serde(default)]
    sig: String,
}

/// Kunci publik penanda tangan update Ovner (Ed25519). Pasangannya (kunci privat) hanya ada di
/// secret GitHub `OVNER_SIGN_KEY`; berkas update yang tidak ditandatangani kunci itu ditolak,
/// walaupun rilis GitHub atau unduhannya diubah orang lain.
pub const UPDATE_PUBLIC_KEY: &str = "bxLf9EtUrIzzyww9yT9aOXceX0ygJwHXCTCIvgA0FXI=";

/// Pesan yang ditandatangani untuk satu update; formatnya dipakai bersama dengan penanda tangan
/// CI (`examples/sign_update.rs`).
#[path = "updsig.rs"]
mod updsig;
pub use updsig::signed_message;

/// Periksa tanda tangan update. Ok(true) = sah, Ok(false) = tidak ada tanda tangan, Err = salah.
pub fn verify_signature(version: &str, build: u64, sha256: &str, sig_b64: &str) -> Result<bool, String> {
    use base64::Engine as _;
    let sig_b64 = sig_b64.trim();
    if sig_b64.is_empty() {
        return Ok(false);
    }
    let key: [u8; 32] = base64::prelude::BASE64_STANDARD.decode(UPDATE_PUBLIC_KEY).ok().and_then(|k| k.try_into().ok()).ok_or("kunci publik rusak")?;
    let key = ed25519_dalek::VerifyingKey::from_bytes(&key).map_err(|e| e.to_string())?;
    let sig = base64::prelude::BASE64_STANDARD.decode(sig_b64).map_err(|_| "tanda tangan bukan base64".to_string())?;
    let sig = ed25519_dalek::Signature::from_slice(&sig).map_err(|_| "tanda tangan rusak".to_string())?;
    key.verify_strict(signed_message(version, build, sha256).as_bytes(), &sig).map_err(|_| "tanda tangan update tidak sah".to_string())?;
    Ok(true)
}

/// Sejak update bertanda tangan pertama kali terlihat, update tanpa tanda tangan ditolak
/// (menghapus tanda tangan dari ovner-latest.json tidak bisa dipakai untuk menurunkan keamanan).
fn check_signed(data_dir: &Path, version: &str, build: u64, sha256: &str, sig: &str) -> Result<(), String> {
    let flag = data_dir.join("update-signed.flag");
    match verify_signature(version, build, sha256, sig)? {
        true => {
            let _ = std::fs::write(&flag, version);
            Ok(())
        }
        false if flag.exists() => Err("update tidak bertanda tangan, dibatalkan".into()),
        false => Ok(()),
    }
}

pub fn parse_version(s: &str) -> Option<(u32, u32, u32)> {
    let s = s.trim().trim_start_matches("ovner-").trim_start_matches('v');
    let mut it = s.split(['.', '-', '+']);
    Some((it.next()?.parse().ok()?, it.next()?.parse().ok()?, it.next().unwrap_or("0").parse().ok()?))
}

pub fn is_newer(remote: &str, local: &str) -> bool {
    matches!((parse_version(remote), parse_version(local)), (Some(r), Some(l)) if r > l)
}

/// Apakah rilis `remote_version` harus dipasang menggantikan exe ini.
fn should_install(remote_version: &str, my_version: &str) -> bool {
    is_newer(remote_version, my_version)
}

pub fn latest_url() -> String {
    format!("https://github.com/{REPO}/releases/latest/download/ovner-latest.json")
}

/// Hapus exe lama sisa update sebelumnya.
pub fn cleanup_old() {
    if let Ok(exe) = std::env::current_exe() {
        let _ = std::fs::remove_file(exe.with_extension("exe.old"));
        let _ = std::fs::remove_file(exe.with_extension("exe.new"));
    }
}

/// Periksa rilis terbaru; bila perlu, pasang exe-nya (aktif saat Ovner dibuka ulang).
/// Mengembalikan versi baru yang sudah siap, None bila sudah terbaru.
#[cfg(windows)]
pub fn check_and_stage(data_dir: &Path) -> Result<Option<String>, String> {
    use sha2::{Digest, Sha256};

    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let meta = data_dir.join("ovner-latest.json");
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    crate::win::download(&format!("{}?t={t}", latest_url()), &meta)?;
    let text = std::fs::read_to_string(&meta).map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(&meta);
    let latest: Latest = serde_json::from_str(text.trim_start_matches('\u{feff}')).map_err(|e| format!("ovner-latest.json: {e}"))?;

    if !should_install(&latest.version, env!("CARGO_PKG_VERSION")) {
        return Ok(None);
    }
    if !latest.url.starts_with(&format!("https://github.com/{REPO}/releases/download/")) {
        return Err("URL update tidak dikenal, dibatalkan".into());
    }
    // Tanda tangan diperiksa sebelum mengunduh: sha256 yang dicocokkan nanti ikut ditandatangani.
    check_signed(data_dir, &latest.version, latest.build, &latest.sha256, &latest.sig)?;
    // Instalasi Program Files: folder exe tidak bisa ditulis tanpa admin. Simpan update di
    // folder data; dipasang dengan izin admin saat Ovner dibuka ulang (apply_machine_update).
    let machine = crate::install::is_machine_copy(&exe);
    let stage_dir = data_dir.join("update");
    if machine && machine_staged(data_dir).is_some_and(|(_, v)| v == latest.version) {
        // Sudah diunduh, tinggal dipasang dengan izin admin.
        return Ok(Some(latest.version));
    }
    let new = if machine {
        std::fs::create_dir_all(&stage_dir).map_err(|e| e.to_string())?;
        stage_dir.join(crate::install::EXE_NAME)
    } else {
        exe.with_extension("exe.new")
    };
    let old = exe.with_extension("exe.old");
    crate::win::download(&latest.url, &new)?;
    let bytes = std::fs::read(&new).map_err(|e| e.to_string())?;
    let got: String = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
    if !got.eq_ignore_ascii_case(latest.sha256.trim()) {
        let _ = std::fs::remove_file(&new);
        return Err("checksum update tidak cocok, dibatalkan".into());
    }
    let label = latest.version.clone();
    if machine {
        // Catat versi + sha256 + tanda tangan asli. Saat dipasang dengan izin admin,
        // machine_staged() memeriksa ulang tanda tangan dan isi berkasnya, sehingga berkas
        // yang ditukar di folder data pengguna tidak bisa dipasang sebagai admin.
        let staged = Staged {
            version: latest.version.clone(),
            build: latest.build,
            sha256: latest.sha256.trim().to_ascii_lowercase(),
            sig: latest.sig.clone(),
        };
        let json = serde_json::to_vec(&staged).map_err(|e| e.to_string())?;
        std::fs::write(stage_dir.join("stage.json"), json).map_err(|e| e.to_string())?;
        return Ok(Some(label));
    }
    let _ = std::fs::remove_file(&old);
    std::fs::rename(&exe, &old).map_err(|e| format!("ganti nama exe lama: {e}"))?;
    if let Err(e) = std::fs::rename(&new, &exe) {
        let _ = std::fs::rename(&old, &exe);
        return Err(format!("pasang exe baru: {e}"));
    }
    Ok(Some(label))
}

/// Update Program Files yang sudah diunduh dan lebih baru dari versi ini: (exe, versi).
/// Tanda tangan rilis dan SHA-256 berkasnya diperiksa lagi di sini: folder data dapat ditulis
/// proses pengguna biasa, sedangkan exe ini nanti dijalankan dengan izin admin.
pub fn machine_staged(data_dir: &Path) -> Option<(std::path::PathBuf, String)> {
    use sha2::{Digest, Sha256};

    let dir = data_dir.join("update");
    let exe = dir.join(crate::install::EXE_NAME);
    let staged: Staged = serde_json::from_slice(&std::fs::read(dir.join("stage.json")).ok()?).ok()?;
    if !exe.is_file() || !is_newer(&staged.version, env!("CARGO_PKG_VERSION")) {
        return None;
    }
    if verify_signature(&staged.version, staged.build, &staged.sha256, &staged.sig) != Ok(true) {
        return None;
    }
    let bytes = std::fs::read(&exe).ok()?;
    let got: String = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect();
    if !got.eq_ignore_ascii_case(staged.sha256.trim()) {
        return None;
    }
    Some((exe, staged.version))
}

#[cfg(not(windows))]
pub fn check_and_stage(_data_dir: &Path) -> Result<Option<String>, String> {
    let _ = (latest_url(), should_install as fn(&str, &str) -> bool);
    let _: Option<Latest> = None;
    Err("update hanya di Windows".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_signature() {
        // Dibuat dengan penanda tangan CI (dulu tools/sign_update.py, kini examples/sign_update.rs;
        // keduanya menghasilkan tanda tangan yang sama karena Ed25519 deterministik) dan kunci
        // privat pasangan UPDATE_PUBLIC_KEY. Uji ini juga menjaga format signed_message.
        let sig = "rmGmg/mpzZ48Xux4FuHtIWo0v+CZ065+dUYOkGSxriwUQrj6K7AIHcAoFmN/lPKknMpkWDY9GoJpXFYRYi5qBQ==";
        assert_eq!(verify_signature("0.8.13", 99, "ABCDEF0123", sig), Ok(true));
        assert!(verify_signature("0.8.14", 99, "abcdef0123", sig).is_err(), "versi lain");
        assert!(verify_signature("0.8.13", 99, "abcdef0124", sig).is_err(), "sha256 lain");
        assert_eq!(verify_signature("0.8.13", 99, "abcdef0123", ""), Ok(false));
        let dir = std::env::temp_dir().join(format!("ovner-sig-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(check_signed(&dir, "0.8.13", 99, "abcdef0123", "").is_ok(), "belum pernah bertanda tangan");
        assert!(check_signed(&dir, "0.8.13", 99, "abcdef0123", sig).is_ok());
        assert!(check_signed(&dir, "0.8.14", 100, "ff", "").is_err(), "setelah bertanda tangan, wajib");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn versions() {
        assert_eq!(parse_version("ovner-v0.1.2"), Some((0, 1, 2)));
        assert_eq!(parse_version("0.2"), Some((0, 2, 0)));
        assert!(is_newer("0.1.1", "0.1.0"));
        assert!(is_newer("v0.10.0", "0.9.9"));
        assert!(!is_newer("0.1.0", "0.1.0"));
        assert!(!is_newer("abc", "0.1.0"));
    }

    #[test]
    fn install_only_newer() {
        assert!(should_install("0.3.1", "0.3.0"));
        assert!(!should_install("0.3.0", "0.3.0"));
        assert!(!should_install("0.2.9", "0.3.0"));
    }
}
