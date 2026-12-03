//! Ekstensi Chrome di Ovner.
//!
//! WebView2 bisa menjalankan ekstensi Chrome yang sudah diekstrak (folder), tetapi tidak punya
//! Chrome Web Store, ikon ekstensi di toolbar, popup, maupun panel samping. Bagian yang hilang
//! itu dibuat di sini:
//! - Pasang dari Chrome Web Store: berkas .crx diunduh dari server pembaruan Google (sama seperti
//!   Chrome), kepala CRX3 dibaca dan tanda tangan RSA kunci ekstensinya diperiksa, daftar isi zip
//!   diperiksa (ukuran, jumlah, nama berkas), isinya diekstrak dengan tar.exe bawaan Windows, lalu
//!   kunci publik ekstensi ditulis ke manifest supaya ID-nya sama persis dengan di Web Store.
//! - Info manifest (nama, versi, ikon, popup/panel samping) untuk tombol ekstensi di toolbar;
//!   popup/panel samping dibuka Ovner di panel kanan jendela.

use base64::Engine as _;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// Folder ekstensi yang dipasang Ovner (dari Web Store).
pub fn root(data: &Path) -> PathBuf {
    data.join("extensions")
}

/// ID ekstensi Chrome: 32 huruf a–p.
pub fn is_id(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|b| (b'a'..=b'p').contains(&b))
}

/// ID ekstensi dari alamat halaman Chrome Web Store (kosong bila bukan halaman ekstensi).
pub fn store_id(url: &str) -> Option<String> {
    let u = url::Url::parse(url).ok()?;
    let host = u.host_str()?;
    let store = host == "chromewebstore.google.com" || (host == "chrome.google.com" && u.path().starts_with("/webstore/"));
    if !store {
        return None;
    }
    let segs: Vec<&str> = u.path_segments()?.collect();
    let pos = segs.iter().position(|s| *s == "detail")?;
    segs[pos + 1..].iter().find(|s| is_id(s)).map(|s| s.to_string())
}

/// ID ekstensi dari kunci publiknya (cara Chrome: SHA-256, 16 byte pertama, tiap nibble → a–p).
pub fn id_from_key(key: &[u8]) -> String {
    let h = Sha256::digest(key);
    h[..16].iter().flat_map(|b| [b >> 4, b & 15]).map(|n| (b'a' + n) as char).collect()
}

/// ID ekstensi dari unduhan .crx yang dicegat: dari alamat server pembaruan
/// (`x=id%3D<id>…`) atau dari nama berkas ("<id>_12345.crx").
pub fn crx_id(url: &str, name: &str) -> Option<String> {
    let dec = url.replace("%3D", "=").replace("%3d", "=").replace("%26", "&");
    if let Some(i) = dec.find("id=") {
        let cand: String = dec[i + 3..].chars().take(32).collect();
        if is_id(&cand) {
            return Some(cand);
        }
    }
    let base: String = name.chars().take(32).collect();
    is_id(&base).then_some(base)
}

/// Alamat unduhan .crx dari server pembaruan Google.
pub fn crx_url(id: &str, chromium: &str) -> String {
    let ver = if chromium.is_empty() { "140.0.0.0" } else { chromium };
    format!("https://clients2.google.com/service/update2/crx?response=redirect&prodversion={ver}&acceptformat=crx3&x=id%3D{id}%26installsource%3Dondemand%26uc")
}

/// Halaman sebuah ekstensi.
pub fn ext_url(id: &str, path: &str) -> String {
    format!("chrome-extension://{id}/{}", path.trim_start_matches('/'))
}

// ---- Membaca berkas CRX ----

fn varint(b: &[u8], i: &mut usize) -> Option<u64> {
    let mut v = 0u64;
    for shift in (0..64).step_by(7) {
        let x = *b.get(*i)?;
        *i += 1;
        v |= ((x & 0x7f) as u64) << shift;
        if x & 0x80 == 0 {
            return Some(v);
        }
    }
    None
}

/// Medan protobuf (nomor, isi) yang bertipe bytes; medan lain dilewati.
fn proto_fields(b: &[u8]) -> Option<Vec<(u64, &[u8])>> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let tag = varint(b, &mut i)?;
        match tag & 7 {
            0 => {
                varint(b, &mut i)?;
            }
            1 => i += 8,
            2 => {
                let n = varint(b, &mut i)? as usize;
                out.push((tag >> 3, b.get(i..i + n)?));
                i += n;
            }
            5 => i += 4,
            _ => return None,
        }
    }
    Some(out)
}

fn u32le(b: &[u8], at: usize) -> Option<usize> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?) as usize)
}

/// Awalan pesan yang ditandatangani di CRX3 (lihat crx3.proto Chromium).
const CRX3_SIGNED: &[u8] = b"CRX3 SignedData\x00";

/// Pecah CRX3 dan periksa tanda tangannya: kunci publik ekstensi dan isi zip. `want` = ID yang
/// diharapkan. Seperti Chrome: kunci yang menghasilkan ID itu harus ada, `crx_id` di bagian
/// bertanda tangan harus cocok dengannya, dan tanda tangan RSA SHA-256 kunci itu atas isi
/// berkas harus sah. Berkas yang isinya diubah (tanpa kunci privat pengembang) ditolak.
/// CRX2 (format lama tanpa crx_id bertanda tangan, sudah ditolak Chrome sejak 2019) ditolak.
pub fn parse_crx<'a>(b: &'a [u8], want: Option<&str>) -> Result<(Vec<u8>, &'a [u8]), String> {
    if b.get(..4) != Some(b"Cr24") {
        return Err("bukan berkas ekstensi Chrome (.crx)".into());
    }
    let bad = || "berkas .crx rusak".to_string();
    match u32le(b, 4).ok_or_else(bad)? {
        3 => {}
        2 => return Err("format .crx lama (CRX2) tidak didukung lagi".into()),
        v => return Err(format!("versi .crx {v} tidak dikenal")),
    }
    let hl = u32le(b, 8).ok_or_else(bad)?;
    let header = b.get(12..12usize.checked_add(hl).ok_or_else(bad)?).ok_or_else(bad)?;
    let zip = &b[12 + hl..];
    // Bukti RSA (kunci, tanda tangan). Kunci pengembang ekstensi (asal ID) selalu RSA; bukti
    // lain (kunci penerbit Web Store, bukti ECDSA) tidak menentukan ID dan tidak diperlukan.
    let mut proofs: Vec<(&[u8], &[u8])> = Vec::new();
    let mut signed_data: Option<&[u8]> = None;
    for (f, v) in proto_fields(header).ok_or_else(bad)? {
        match f {
            2 => {
                let p = proto_fields(v).ok_or_else(bad)?;
                let get = |n: u64| p.iter().find(|(f, _)| *f == n).map(|(_, x)| *x);
                if let (Some(k), Some(s)) = (get(1), get(2)) {
                    proofs.push((k, s));
                }
            }
            10000 => signed_data = Some(v),
            _ => {}
        }
    }
    let signed_data = signed_data.ok_or("berkas .crx tanpa bagian bertanda tangan")?;
    let signed_id = proto_fields(signed_data).and_then(|x| x.into_iter().find(|(n, _)| *n == 1).map(|(_, id)| id)).ok_or_else(bad)?;
    // Kunci milik ekstensi = kunci yang hash-nya sama dengan crx_id di bagian bertanda tangan.
    let (key, sig) = proofs.into_iter().find(|(k, _)| Sha256::digest(k)[..16] == *signed_id).ok_or("berkas .crx tidak ditandatangani kunci ekstensinya")?;
    if let Some(w) = want {
        if id_from_key(key) != w {
            return Err(format!("berkas .crx bukan milik ekstensi {w}"));
        }
    }
    let len = (signed_data.len() as u32).to_le_bytes();
    if !crate::rsasig::verify_pkcs1_sha256(key, &[CRX3_SIGNED, &len, signed_data, zip], sig) {
        return Err("tanda tangan berkas .crx tidak sah (isinya diubah atau rusak)".into());
    }
    if zip.get(..4) != Some(b"PK\x03\x04") {
        return Err(bad());
    }
    Ok((key.to_vec(), zip))
}

/// Batas isi ekstensi setelah diekstrak: ekstensi Web Store terbesar pun jauh di bawahnya.
const MAX_UNZIPPED: u64 = 512 * 1024 * 1024;
const MAX_ENTRIES: usize = 20_000;

/// Periksa daftar isi zip (central directory) sebelum diekstrak: jumlah berkas, ukuran total
/// setelah diekstrak, dan nama berkas (tanpa `..`, jalur absolut, atau huruf drive). Ukuran
/// yang tertulis bisa dipalsukan, jadi ekstraksi juga diawasi (lihat `unzip`).
pub fn check_zip(zip: &[u8]) -> Result<(), String> {
    let bad = || "isi .crx bukan zip yang sah".to_string();
    let u16le = |at: usize| -> Option<usize> { Some(u16::from_le_bytes(zip.get(at..at + 2)?.try_into().ok()?) as usize) };
    // Akhir central directory: tanda PK\5\6 dalam 64 KB terakhir (setelahnya hanya komentar).
    let from = zip.len().saturating_sub(22 + 65535);
    let eocd = (from..zip.len().saturating_sub(21)).rev().find(|&i| zip[i..i + 4] == *b"PK\x05\x06").ok_or_else(bad)?;
    let entries = u16le(eocd + 10).ok_or_else(bad)?;
    let cd_off = u32le(zip, eocd + 16).ok_or_else(bad)?;
    if entries == 0xffff || cd_off == 0xffff_ffff {
        return Err("isi ekstensi terlalu besar (zip64)".into());
    }
    if entries > MAX_ENTRIES {
        return Err(format!("isi ekstensi terlalu banyak berkas ({entries})"));
    }
    let (mut at, mut total) = (cd_off, 0u64);
    for _ in 0..entries {
        if zip.get(at..at + 4) != Some(b"PK\x01\x02") {
            return Err(bad());
        }
        let size = u32le(zip, at + 24).ok_or_else(bad)? as u64;
        let (nl, xl, cl) = (u16le(at + 28).ok_or_else(bad)?, u16le(at + 30).ok_or_else(bad)?, u16le(at + 32).ok_or_else(bad)?);
        let name = String::from_utf8_lossy(zip.get(at + 46..at + 46 + nl).ok_or_else(bad)?).replace('\\', "/");
        if name.starts_with('/') || name.contains(':') || name.split('/').any(|s| s == "..") {
            return Err(format!("nama berkas tidak aman di dalam .crx: {name}"));
        }
        total += size;
        if total > MAX_UNZIPPED {
            return Err("isi ekstensi terlalu besar setelah diekstrak".into());
        }
        at += 46 + nl + xl + cl;
    }
    Ok(())
}

/// Ukuran total berkas di dalam folder (rekursif).
fn dir_size(dir: &Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(dir) else { return 0 };
    rd.flatten()
        .map(|e| match e.file_type() {
            Ok(t) if t.is_dir() => dir_size(&e.path()),
            Ok(_) => e.metadata().map(|m| m.len()).unwrap_or(0),
            Err(_) => 0,
        })
        .sum()
}

// ---- Memasang ----

fn unzip(zip: &Path, dest: &Path) -> Result<(), String> {
    use std::io::Read as _;
    // tar.exe bawaan Windows 10 (1803+) bisa mengekstrak zip; tidak perlu pustaka tambahan.
    let tar = std::env::var_os("SystemRoot").map(|r| PathBuf::from(r).join("System32").join("tar.exe")).filter(|p| p.exists()).unwrap_or_else(|| PathBuf::from("tar"));
    let mut cmd = std::process::Command::new(tar);
    cmd.arg("-xf").arg(zip).arg("-C").arg(dest).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped());
    crate::video::hide_window(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| format!("tar.exe tidak bisa dijalankan: {e}"))?;
    // Pesan galat dibaca di thread lain supaya tar.exe tidak tertahan saat pipanya penuh.
    let stderr = child.stderr.take().map(|mut e| {
        std::thread::spawn(move || {
            let mut s = String::new();
            let _ = e.read_to_string(&mut s);
            s
        })
    });
    // Diawasi: ukuran di daftar isi zip bisa dipalsukan (zip bomb), jadi tar.exe dihentikan
    // bila hasil ekstrak melewati batas atau ekstraksi terlalu lama.
    let t0 = std::time::Instant::now();
    let status = loop {
        if let Some(st) = child.try_wait().map_err(|e| e.to_string())? {
            break st;
        }
        let too_big = dir_size(dest) > MAX_UNZIPPED;
        if too_big || t0.elapsed() > std::time::Duration::from_secs(120) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(if too_big { "isi ekstensi terlalu besar setelah diekstrak, dibatalkan".into() } else { "ekstraksi ekstensi terlalu lama, dibatalkan".into() });
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    };
    if !status.success() {
        let err = stderr.and_then(|h| h.join().ok()).unwrap_or_default();
        return Err(format!("isi ekstensi gagal diekstrak: {}", err.trim()));
    }
    Ok(())
}

fn read_manifest(dir: &Path) -> Option<serde_json::Value> {
    let text = std::fs::read_to_string(dir.join("manifest.json")).ok()?;
    serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()
}

/// Pasang isi .crx ke `<data>/extensions/<id>`. Mengembalikan foldernya.
pub fn install_crx(data: &Path, id: &str, crx: &[u8]) -> Result<PathBuf, String> {
    let (key, zip) = parse_crx(crx, Some(id))?;
    check_zip(zip)?;
    let base = root(data);
    std::fs::create_dir_all(&base).map_err(|e| e.to_string())?;
    let tmp = base.join(format!(".{id}-baru"));
    let zf = base.join(format!(".{id}.zip"));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
    std::fs::write(&zf, zip).map_err(|e| e.to_string())?;
    let r = unzip(&zf, &tmp);
    let _ = std::fs::remove_file(&zf);
    if let Err(e) = r {
        let _ = std::fs::remove_dir_all(&tmp);
        return Err(e);
    }
    // _metadata = tanda tangan Web Store untuk Chrome; tidak dipakai WebView2.
    let _ = std::fs::remove_dir_all(tmp.join("_metadata"));
    let Some(mut m) = read_manifest(&tmp) else {
        let _ = std::fs::remove_dir_all(&tmp);
        return Err("manifest.json ekstensi tidak terbaca".into());
    };
    if m.get("key").is_none() {
        m["key"] = base64::prelude::BASE64_STANDARD.encode(&key).into();
        let _ = std::fs::write(tmp.join("manifest.json"), serde_json::to_string_pretty(&m).unwrap_or_default());
    }
    let dest = base.join(id);
    swap_dir(&tmp, &dest)?;
    Ok(dest)
}

/// Ganti folder `dest` dengan `new` tanpa pernah meninggalkan `dest` setengah terhapus: yang lama
/// dipindah dulu (rename satu langkah, gagal utuh bila ada berkas yang sedang dipakai
/// WebView2), yang baru dipasang, baru yang lama dibuang. Gagal di mana pun: yang lama kembali.
/// (Dulu `remove_dir_all` lalu `rename`: berkas terkunci membuat ekstensi lama rusak sebagian.)
fn swap_dir(new: &Path, dest: &Path) -> Result<(), String> {
    let mut name = dest.file_name().unwrap_or_default().to_os_string();
    name.push(".lama");
    let old = dest.with_file_name(name);
    let _ = std::fs::remove_dir_all(&old);
    let had_old = dest.exists();
    if had_old {
        if let Err(e) = std::fs::rename(dest, &old) {
            let _ = std::fs::remove_dir_all(new);
            return Err(format!("ekstensi lama sedang dipakai, tidak bisa diganti (tutup tab yang memakainya lalu coba lagi): {e}"));
        }
    }
    if let Err(e) = std::fs::rename(new, dest) {
        if had_old {
            let _ = std::fs::rename(&old, dest);
        }
        let _ = std::fs::remove_dir_all(new);
        return Err(format!("folder ekstensi tidak bisa dipindah: {e}"));
    }
    let _ = std::fs::remove_dir_all(&old);
    Ok(())
}

/// Simpan berkas .crx asli (untuk dibagikan/diperiksa) ke `dir`; nama "<nama ekstensi> <versi>.crx".
pub fn save_crx(dir: &Path, name: &str, version: &str, crx: &[u8]) -> Result<PathBuf, String> {
    let clean: String = name.chars().map(|c| if "\\/:*?\"<>|".contains(c) || c.is_control() { ' ' } else { c }).collect();
    let stem = format!("{} {}", clean.split_whitespace().collect::<Vec<_>>().join(" "), version).trim().to_string();
    let _ = std::fs::create_dir_all(dir);
    let mut p = dir.join(format!("{stem}.crx"));
    let mut n = 1;
    while p.exists() {
        p = dir.join(format!("{stem} ({n}).crx"));
        n += 1;
    }
    std::fs::write(&p, crx).map_err(|e| e.to_string())?;
    Ok(p)
}

/// Unduh .crx sebuah ekstensi dari Chrome Web Store (memblokir; panggil dari thread latar).
pub fn download(id: &str, chromium: &str) -> Result<Vec<u8>, String> {
    download_from(&crx_url(id, chromium))
}

pub fn download_from(url: &str) -> Result<Vec<u8>, String> {
    let r = crate::net::get(url, &[("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36")])?;
    if r.status != 200 {
        return Err(format!("Chrome Web Store menolak unduhan (HTTP {})", r.status));
    }
    if r.body.get(..4) != Some(b"Cr24") {
        return Err("Chrome Web Store tidak memberikan berkas ekstensi (mungkin ekstensi ini sudah dihapus atau berbayar)".into());
    }
    Ok(r.body)
}

// ---- Info untuk toolbar ----

#[derive(Serialize, Clone, Debug, Default)]
pub struct Info {
    pub dir: String,
    /// ID dari kunci di manifest (ekstensi Web Store); kosong = belum diketahui sampai dimuat.
    pub id: String,
    pub name: String,
    pub version: String,
    /// Halaman popup/panel samping (relatif), kosong bila ekstensi tidak punya.
    pub panel: String,
    /// "side" (panel samping), "popup", atau "".
    pub kind: String,
    pub icon: String,
    pub perms: Vec<String>,
    /// Dipasang Ovner dari Web Store (folder di dalam data Ovner).
    pub store: bool,
}

fn localize(dir: &Path, m: &serde_json::Value, s: &str) -> String {
    let Some(key) = s.strip_prefix("__MSG_").and_then(|k| k.strip_suffix("__")) else { return s.to_string() };
    let key = key.to_lowercase();
    let mut locales = vec!["id".to_string(), "en".to_string()];
    if let Some(d) = m["default_locale"].as_str() {
        locales.push(d.to_string());
    }
    for loc in locales {
        let Ok(t) = std::fs::read_to_string(dir.join("_locales").join(&loc).join("messages.json")) else { continue };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(t.trim_start_matches('\u{feff}')) else { continue };
        if let Some(obj) = v.as_object() {
            if let Some((_, msg)) = obj.iter().find(|(k, _)| k.to_lowercase() == key) {
                if let Some(text) = msg["message"].as_str() {
                    return text.to_string();
                }
            }
        }
    }
    s.to_string()
}

pub fn info(dir: &Path, data: &Path) -> Option<Info> {
    let m = read_manifest(dir)?;
    let name = localize(dir, &m, m["name"].as_str().unwrap_or("Ekstensi"));
    let id = m["key"].as_str().and_then(|k| base64::prelude::BASE64_STANDARD.decode(k.trim()).ok()).map(|k| id_from_key(&k)).unwrap_or_default();
    let (panel, kind) = if let Some(p) = m["side_panel"]["default_path"].as_str() {
        (p.to_string(), "side")
    } else if let Some(p) = ["action", "browser_action", "page_action"].iter().find_map(|k| m[*k]["default_popup"].as_str()) {
        (p.to_string(), "popup")
    } else {
        (String::new(), "")
    };
    // Ikon: ukuran terdekat ≥ 32 px.
    let mut icons: Vec<(u32, String)> = m["icons"].as_object().map(|o| o.iter().filter_map(|(k, v)| Some((k.parse().ok()?, v.as_str()?.to_string()))).collect()).unwrap_or_default();
    icons.sort();
    let pick = icons.iter().find(|(n, _)| *n >= 32).or(icons.last()).map(|(_, p)| p.clone());
    let icon = pick
        .and_then(|p| std::fs::read(dir.join(p.trim_start_matches('/'))).ok())
        .filter(|b| b.len() < 64 * 1024)
        .map(|b| {
            let mime = if b.starts_with(b"\x89PNG") { "image/png" } else if b.starts_with(b"<svg") || b.starts_with(b"<?xml") { "image/svg+xml" } else { "image/png" };
            format!("data:{mime};base64,{}", base64::prelude::BASE64_STANDARD.encode(&b))
        })
        .unwrap_or_default();
    let perms = m["permissions"].as_array().map(|a| a.iter().filter_map(|p| p.as_str().map(String::from)).collect()).unwrap_or_default();
    Some(Info {
        dir: dir.display().to_string(),
        id,
        name,
        version: m["version"].as_str().unwrap_or("").to_string(),
        panel,
        kind: kind.to_string(),
        icon,
        perms,
        store: dir.starts_with(root(data)),
    })
}

// ---- Membuat .crx (untuk uji GitHub: server uji menyajikan ekstensi buatan) ----

fn crc32(data: &[u8]) -> u32 {
    let mut c = 0xFFFF_FFFFu32;
    for &b in data {
        c ^= b as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
        }
    }
    !c
}

/// Zip tanpa kompresi (stored).
pub fn zip_stored(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, body) in files {
        let off = out.len() as u32;
        let crc = crc32(body);
        let n = name.as_bytes();
        let mut h = Vec::new();
        h.extend_from_slice(&[0x50, 0x4b, 0x03, 0x04, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        h.extend_from_slice(&crc.to_le_bytes());
        h.extend_from_slice(&(body.len() as u32).to_le_bytes());
        h.extend_from_slice(&(body.len() as u32).to_le_bytes());
        h.extend_from_slice(&(n.len() as u16).to_le_bytes());
        h.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&h);
        out.extend_from_slice(n);
        out.extend_from_slice(body);
        let mut c = vec![0x50, 0x4b, 0x01, 0x02, 20, 0, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        c.extend_from_slice(&crc.to_le_bytes());
        c.extend_from_slice(&(body.len() as u32).to_le_bytes());
        c.extend_from_slice(&(body.len() as u32).to_le_bytes());
        c.extend_from_slice(&(n.len() as u16).to_le_bytes());
        c.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        c.extend_from_slice(&off.to_le_bytes());
        c.extend_from_slice(n);
        central.extend_from_slice(&c);
    }
    let cd_off = out.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&[0x50, 0x4b, 0x05, 0x06, 0, 0, 0, 0]);
    out.extend_from_slice(&(files.len() as u16).to_le_bytes());
    out.extend_from_slice(&(files.len() as u16).to_le_bytes());
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&cd_off.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn pb_bytes(field: u64, v: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut tag = (field << 3) | 2;
    loop {
        let b = (tag & 0x7f) as u8;
        tag >>= 7;
        out.push(if tag > 0 { b | 0x80 } else { b });
        if tag == 0 {
            break;
        }
    }
    let mut n = v.len() as u64;
    loop {
        let b = (n & 0x7f) as u8;
        n >>= 7;
        out.push(if n > 0 { b | 0x80 } else { b });
        if n == 0 {
            break;
        }
    }
    out.extend_from_slice(v);
    out
}

/// Pesan CRX3 yang ditandatangani kunci `key` untuk isi `zip` (dipakai membuat tanda tangan uji:
/// `openssl dgst -sha256 -sign kunci.pem` atas hasil ini).
pub fn crx3_message(key: &[u8], zip: &[u8]) -> Vec<u8> {
    let signed = pb_bytes(1, &Sha256::digest(key)[..16]);
    [CRX3_SIGNED, &(signed.len() as u32).to_le_bytes(), &signed, zip].concat()
}

/// CRX3 dengan kunci publik `key` dan tanda tangan RSA SHA-256 `sig` atas [`crx3_message`].
/// Mengembalikan (id, crx).
pub fn build_crx(key: &[u8], sig: &[u8], zip: &[u8]) -> (String, Vec<u8>) {
    let id = id_from_key(key);
    let crx_id = &Sha256::digest(key)[..16];
    let mut header = pb_bytes(2, &[pb_bytes(1, key), pb_bytes(2, sig)].concat());
    header.extend(pb_bytes(10000, &pb_bytes(1, crx_id)));
    let mut out = b"Cr24".to_vec();
    out.extend_from_slice(&3u32.to_le_bytes());
    out.extend_from_slice(&(header.len() as u32).to_le_bytes());
    out.extend_from_slice(&header);
    out.extend_from_slice(zip);
    (id, out)
}

/// Kunci publik RSA uji (DER) untuk ekstensi buatan server uji.
pub const TEST_KEY_B64: &str = "MIIBIjANBgkqhkiG9w0BAQEFAAOCAQ8AMIIBCgKCAQEAuL+wSAG5E9Pkdht0ghqiej0I5a4aykf0E2SiRBRwEnxPF0gfCNUC/al3mmEYZbE4ivuSQjsvdEjQWpzOlXtzC6hWEvoidjcIQMA+dqOq2FZxFzn4UdEyc3u8mYy+eWSf4ZKoC4ub1vf3OgSxSTzknwlOjBLzXQd2GBG3tJJ8oO7lnTskIxqIXHZmVKnNAlGfRDTj/LCOdZxUxE0PhFHGUg+slHC6QqbbWU4zKSun+A8jpQKFV27SNN/QbO4m8/Fl0G3Yw42whnhiFvGoN7gRxyePfAFA76k4So123AJBXoEiQMvsyFmRpkPyzNCqyD9/r/jZfnjcdfJ1GUzE5PGofQIDAQAB";

/// Tanda tangan RSA SHA-256 kunci uji (kunci privatnya hanya dipakai sekali saat membuat nilai
/// ini, tidak disimpan) atas [`crx3_message`] untuk isi [`test_zip`]. Isi ekstensi uji berubah =
/// tanda tangan ini harus dibuat ulang dengan kunci baru (dan TEST_KEY_B64 ikut diganti).
pub const TEST_SIG_B64: &str = "ZqrgRaYaijyf5F//9DFsyW7mXs9oWkRe/Ne/u7kNYTn4h7KOouMi8NbraMAFmL1IkQsq2qwn62IPlsDJnNtAq4LJDbMK6Cj+YAupp6LpOb+zBt8aKXYlopyrG7c3Dhuc6jciVOg3Y62nUmmQKqXpZVHizFAws7pxGLFk3heZuntA3whfJGZ0IbEyMbgW2Ie3XCBoJ621TjYV3UOVYZsZQq1cxQNhkKyThWiHa+//IBBmUl+1evf0CzaDak7J5CO/B6ghj5cb0VeXb+VAFUimhSGD1dwWABjxM/yezucCOg5Bpax/w4b62aKAhDuE3pmHLtu4DJKPV0BjzHAyjIDAIA==";

/// Isi ekstensi uji: skrip konten menandai halaman, panel samping berjudul "Panel Uji Ovner".
pub fn test_zip() -> Vec<u8> {
    let manifest = br#"{"manifest_version":3,"name":"Ovner Uji Ekstensi","version":"1.0",
"content_scripts":[{"matches":["http://127.0.0.1/*"],"js":["cs.js"],"run_at":"document_end"}],
"side_panel":{"default_path":"panel.html"},"permissions":["storage"]}"#;
    let cs = b"document.documentElement.setAttribute('data-ovner-ext','1');";
    let panel = b"<!doctype html><title>Panel Uji Ovner</title><p id=p>panel ekstensi</p>";
    zip_stored(&[("manifest.json", manifest), ("cs.js", cs), ("panel.html", panel)])
}

/// Ekstensi uji bertanda tangan sah: (id, crx).
pub fn test_crx() -> (String, Vec<u8>) {
    let key = base64::prelude::BASE64_STANDARD.decode(TEST_KEY_B64).unwrap_or_default();
    let sig = base64::prelude::BASE64_STANDARD.decode(TEST_SIG_B64).unwrap_or_default();
    build_crx(&key, &sig, &test_zip())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_urls() {
        let id = "pgjckoablokakigdlgbhdmeohbklphli";
        assert_eq!(store_id(&format!("https://chromewebstore.google.com/detail/copyclip-clipboard-histor/{id}?hl=en")).as_deref(), Some(id));
        assert_eq!(store_id(&format!("https://chromewebstore.google.com/detail/{id}")).as_deref(), Some(id));
        assert_eq!(store_id(&format!("https://chrome.google.com/webstore/detail/x/{id}")).as_deref(), Some(id));
        assert_eq!(store_id("https://chromewebstore.google.com/category/extensions"), None);
        assert_eq!(store_id(&format!("https://example.com/detail/{id}")), None);
    }

    #[test]
    fn crx_ids_from_intercepted_downloads() {
        let id = "pgjckoablokakigdlgbhdmeohbklphli";
        assert_eq!(crx_id(&crx_url(id, "157.0"), "").as_deref(), Some(id));
        assert_eq!(crx_id("https://clients2.googleusercontent.com/crx/blobs/AbC/x.crx", &format!("{id}_15820.crx")).as_deref(), Some(id));
        assert_eq!(crx_id("https://example.com/a.crx", "a.crx"), None);
    }

    #[test]
    fn crx_roundtrip_and_id_check() {
        let (id, crx) = test_crx();
        assert!(is_id(&id));
        let (key, zip) = parse_crx(&crx, Some(&id)).unwrap();
        assert_eq!(id_from_key(&key), id);
        assert!(zip.starts_with(b"PK\x03\x04"));
        assert!(parse_crx(&crx, Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")).is_err());
        assert!(parse_crx(b"PK\x03\x04", None).is_err());
        check_zip(zip).unwrap();
    }

    #[test]
    fn crx_yang_diubah_ditolak() {
        let (id, crx) = test_crx();
        // Satu byte isi zip diubah: tanda tangan tidak cocok lagi.
        let mut t = crx.clone();
        let last = t.len() - 30;
        t[last] ^= 1;
        assert!(parse_crx(&t, Some(&id)).unwrap_err().contains("tanda tangan"));
        // Isi lain dengan tanda tangan lama.
        let key = base64::prelude::BASE64_STANDARD.decode(TEST_KEY_B64).unwrap();
        let sig = base64::prelude::BASE64_STANDARD.decode(TEST_SIG_B64).unwrap();
        let (_, other) = build_crx(&key, &sig, &zip_stored(&[("manifest.json", b"{}")]));
        assert!(parse_crx(&other, Some(&id)).is_err());
        // Tanda tangan sampah.
        let (_, junk) = build_crx(&key, &[7u8; 256], &test_zip());
        assert!(parse_crx(&junk, Some(&id)).is_err());
        // CRX2 ditolak.
        let mut v2 = crx.clone();
        v2[4] = 2;
        assert!(parse_crx(&v2, None).is_err());
    }

    #[test]
    fn zip_berbahaya_ditolak() {
        assert!(check_zip(&zip_stored(&[("a/b.js", b"x")])).is_ok());
        assert!(check_zip(&zip_stored(&[("../keluar.js", b"x")])).is_err());
        assert!(check_zip(&zip_stored(&[("a/../../keluar.js", b"x")])).is_err());
        assert!(check_zip(&zip_stored(&[("/abs.js", b"x")])).is_err());
        assert!(check_zip(&zip_stored(&[("C:x.js", b"x")])).is_err());
        assert!(check_zip(&zip_stored(&[("..\\keluar.js", b"x")])).is_err());
        // Ukuran setelah ekstrak yang tertulis di daftar isi: 2 × 300 MB > batas.
        let mut z = zip_stored(&[("a", b"x"), ("b", b"y")]);
        let cd = u32le(&z, z.len() - 6).unwrap();
        for at in [cd, cd + 47] {
            z[at + 24..at + 28].copy_from_slice(&(300u32 << 20).to_le_bytes());
        }
        assert!(check_zip(&z).unwrap_err().contains("terlalu besar"));
        assert!(check_zip(b"bukan zip").is_err());
    }

    #[test]
    fn known_extension_id() {
        // Kunci uji → ID dihitung seperti Chrome (16 byte SHA-256, nibble a–p).
        let key = base64::prelude::BASE64_STANDARD.decode(TEST_KEY_B64).unwrap();
        let id = id_from_key(&key);
        assert_eq!(id.len(), 32);
        assert!(id.bytes().all(|b| (b'a'..=b'p').contains(&b)));
    }

    #[test]
    fn manifest_info() {
        let d = std::env::temp_dir().join(format!("ovner-ext-uji-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("_locales/en")).unwrap();
        std::fs::write(d.join("manifest.json"), format!(r#"{{"manifest_version":3,"name":"__MSG_appName__","default_locale":"en","version":"2.1","key":"{TEST_KEY_B64}","side_panel":{{"default_path":"/side.html"}},"permissions":["sidePanel","storage"]}}"#)).unwrap();
        std::fs::write(d.join("_locales/en/messages.json"), r#"{"appName":{"message":"CopyClip Uji"}}"#).unwrap();
        let i = info(&d, Path::new("/tidak-ada")).unwrap();
        assert_eq!(i.name, "CopyClip Uji");
        assert_eq!(i.kind, "side");
        assert_eq!(i.panel, "/side.html");
        assert_eq!(ext_url(&i.id, &i.panel), format!("chrome-extension://{}/side.html", i.id));
        assert_eq!(i.perms, vec!["sidePanel", "storage"]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn swap_dir_mengganti_dan_tidak_merusak_yang_lama() {
        let d = std::env::temp_dir().join(format!("ovner-swap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let (dest, new) = (d.join("ext"), d.join(".ext-baru"));
        // Pemasangan pertama.
        std::fs::create_dir_all(&new).unwrap();
        std::fs::write(new.join("v.txt"), "1").unwrap();
        swap_dir(&new, &dest).unwrap();
        assert_eq!(std::fs::read_to_string(dest.join("v.txt")).unwrap(), "1");
        assert!(!new.exists());
        // Pembaruan: yang lama diganti penuh, tanpa sisa ".lama".
        std::fs::create_dir_all(&new).unwrap();
        std::fs::write(new.join("v.txt"), "2").unwrap();
        std::fs::write(new.join("baru.txt"), "x").unwrap();
        swap_dir(&new, &dest).unwrap();
        assert_eq!(std::fs::read_to_string(dest.join("v.txt")).unwrap(), "2");
        assert!(dest.join("baru.txt").exists() && !d.join("ext.lama").exists());
        // Gagal memasang yang baru (folder baru tidak ada): yang lama kembali utuh.
        assert!(swap_dir(&d.join("tidak-ada"), &dest).is_err());
        assert_eq!(std::fs::read_to_string(dest.join("v.txt")).unwrap(), "2");
        assert!(dest.join("baru.txt").exists() && !d.join("ext.lama").exists());
        std::fs::remove_dir_all(&d).unwrap();
    }
}
