//! Ovner: browser ringan untuk Windows di atas WebView2 (mesin Edge yang sudah ada di Windows)
//! dengan pemblokir iklan Brave (`adblock-rust`), tab yang ditidurkan otomatis, tray yang
//! menekan RAM, dan instalasi tanpa hak admin.

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
// Sebagian kode hanya dipakai di Windows; di Linux (untuk pengujian) jangan dianggap mati.
#![cfg_attr(not(windows), allow(dead_code))]
#![recursion_limit = "256"]

mod blocker;
mod i18n;
mod icon;
mod import;
mod install;
#[cfg(windows)]
mod netfilter;
mod antiblock;
mod anubis;
mod catalog;
mod dlengine;
mod video;
mod usage;
mod settings;
mod fonts;
mod net;
mod translate;
mod tts;
mod extras;
use extras::TrState;
mod setup_ui;
mod vault;
mod shields;
mod store;
mod update;
mod versions;
mod sites;
mod win;
mod memtrim;
mod defaults;
mod logging;
mod metrics;
mod heap;
mod extensions;
mod rsasig;
mod selftest;
mod citest;
mod testserver;

/// Heap Rust Ovner dihitung untuk diagnostik RAM (lihat heap.rs).
#[global_allocator]
static HEAP: heap::Counting = heap::Counting;

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tao::dpi::LogicalSize;
use tao::event::{Event, StartCause, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoop, EventLoopBuilder, EventLoopProxy, EventLoopWindowTarget};
use tao::window::{Icon, Window, WindowBuilder};
use tray_icon::menu::{CheckMenuItem, IsMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu};
use tray_icon::{TrayIcon, TrayIconBuilder, TrayIconEvent};
use wry::dpi::{LogicalPosition as WLogicalPosition, LogicalSize as WLogicalSize};
use wry::{NewWindowResponse, PageLoadEvent, PermissionKind, PermissionResponse, Rect, WebContext, WebView, WebViewBuilder};

use blocker::Blocker;
use i18n::{t, tf, Lang};
use settings::{host_in, toggle_host, Settings};
use store::Store;

const TOOLBAR_HTML: &str = include_str!("ui/toolbar.html");
const SIDEBAR_HTML: &str = include_str!("ui/sidebar.html");
/// Lebar panel ekstensi (popup / panel samping ekstensi Chrome).
const EXT_PANEL_W: f64 = 380.0;
const SIDEBAR_W: f64 = 230.0;
const NEWTAB_HTML: &str = include_str!("ui/newtab.html");
const SETTINGS_HTML: &str = include_str!("ui/settings.html");
const HISTORY_HTML: &str = include_str!("ui/history.html");
const BOOKMARKS_HTML: &str = include_str!("ui/bookmarks.html");
const TASKS_HTML: &str = include_str!("ui/tasks.html");
const SETUP_HTML: &str = include_str!("ui/setup.html");
const HTTPS_HTML: &str = include_str!("ui/https.html");
const DIAGNOSTICS_HTML: &str = include_str!("ui/diagnostics.html");
const SESSIONS_HTML: &str = include_str!("ui/sessions.html");
const PASSWORDS_HTML: &str = include_str!("ui/passwords.html");
const DOWNLOADS_HTML: &str = include_str!("ui/downloads.html");

/// Satu unduhan di riwayat unduhan.
#[derive(Serialize, Deserialize, Clone, Debug)]
struct Download {
    #[serde(skip)]
    id: u64,
    url: String,
    path: String,
    name: String,
    total: i64,
    received: i64,
    /// "progress", "paused", "done", atau "failed".
    state: String,
    time: u64,
    /// Diunduh mesin multi-koneksi Ovner (bisa dijeda/dilanjutkan).
    #[serde(default)]
    engine: bool,
    #[serde(skip)]
    speed: u64,
    #[serde(skip)]
    conns: usize,
    /// Video yang diunduh lewat yt-dlp.
    #[serde(default)]
    video: bool,
    #[serde(skip)]
    tab: u64,
    /// Video yang ditunda ("Nanti" di dialog unduh video): dimulai saat dilanjutkan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vspec: Option<video::Spec>,
    /// Alasan gagal (ditampilkan di daftar unduhan; dulu ditempel ke nama berkas).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    error: String,
    /// Video tersimpan tetapi subtitlenya gagal: pilihan subtitle disimpan untuk tombol
    /// "Coba unduh subtitle lagi".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    subs_retry: Option<video::Spec>,
}

/// Kabar jalur koneksi Ovner untuk PDF (nomor jalur, isi).
#[derive(Debug)]
enum RaceMsg {
    Progress(usize, u64),
    Attempt(usize, u32),
    Failed(usize, String),
    Done(usize, Result<u64, String>),
}

/// Jumlah jalur koneksi Ovner (WinHTTP) untuk PDF yang dibuat server tanpa Range. Server tidak
/// bisa dibagi per bagian, jadi tiap jalur mengunduh seluruh berkas; yang pertama selesai utuh
/// dipakai. Dua jalur: bila satu diputus server di tengah (log 0.8.10: putus di 99,8%), jalur
/// lain sudah jauh berjalan, tidak mengulang dari nol.
const RACE_LANES: usize = 2;

#[derive(Default, Clone)]
struct Lane {
    received: u64,
    /// Saat jalur ini mulai menerima data (percobaan sekarang).
    t0: Option<Instant>,
    done: bool,
}

/// Koneksi Ovner untuk PDF: diunduh ulang lewat WinHTTP dengan cookie situs, berlomba dengan
/// pembacaan respons halaman. Server SIPP mengirim pelan lewat jalur halaman (±33 KB/dtk) tetapi
/// lebih cepat lewat WinHTTP (±150 KB/dtk), tanpa Range, dan kadang memutus koneksi. Mana yang
/// selesai utuh lebih dulu, itulah yang disimpan.
struct PdfRace {
    req: dlengine::Request,
    /// Awalan berkas sementara tiap jalur (`{base}.ovnerraceN`).
    base: String,
    /// Mulai setelah ini (bila pembacaan respons belum selesai).
    due: Instant,
    started: bool,
    cancel: Arc<std::sync::atomic::AtomicBool>,
    lanes: Vec<Lane>,
    /// Byte terjauh dari semua jalur.
    received: u64,
    finished: bool,
    /// Posisi pembacaan respons saat jalur pertama mulai menerima data.
    t0: Option<(Instant, i64)>,
    /// Sudah diputuskan mana yang dipertahankan (yang lebih lambat dihentikan).
    decided: bool,
    /// Sudah dijalankan ulang sekali setelah respons halaman putus.
    restarted: bool,
}

impl PdfRace {
    fn lanes_running(&self) -> usize {
        if !self.started || self.finished {
            return 0;
        }
        self.lanes.iter().filter(|l| !l.done).count()
    }
}

/// Info tambahan unduhan untuk kotak unduhan (seperti IDM/Mister Download Manager).
#[derive(Default)]
struct DlMeta {
    /// Kabar persiapan unduhan video (mengunduh yt-dlp/ffmpeg/Deno), tampil di baris status.
    note: String,
    started: Option<Instant>,
    /// (waktu, byte) sampel terakhir untuk menghitung kecepatan unduhan WebView2.
    last: Option<(Instant, i64)>,
    /// Server: host, IP, negara, kota, penyedia, jarak (km).
    server: Value,
    eta: u64,
    /// Sedang menguji server sebelum mulai (ditampilkan langsung supaya terasa instan).
    connecting: bool,
    /// Bisa dilanjutkan (server mendukung Range): Some(true/false) bila sudah diketahui.
    resumable: Option<bool>,
    /// Alamat untuk mencari lokasi server (mirror hasil pengalihan), kosong = alamat unduhan.
    lookup_url: String,
    /// PDF yang dibaca Ovner langsung dari respons halaman (bukan unduhan WebView2).
    pdf: bool,
    /// Byte yang sudah dibaca dari respons halaman (PDF).
    stream_received: i64,
    /// Pembacaan respons PDF sudah berhenti (gagal); koneksi kedua mungkin masih berjalan.
    stream_dead: bool,
    /// PDF sudah selesai lewat koneksi kedua.
    race_won: bool,
    /// Dibatalkan pengguna.
    user_cancel: bool,
    /// Berkas program/arsip menunggu jawaban Simpan/Buang (id pemeriksaan WebView2).
    confirm: Option<u64>,
}
const PAGE_CSS: &str = include_str!("ui/page.css");
/// Halaman internal disajikan lewat protokol `ovner://`. Di Windows, wry memetakannya ke
/// `http://ovner.<nama>/` (WebView2 belum mendukung skema sendiri secara penuh).
#[cfg(windows)]
const INTERNAL_PREFIX: &str = "http://ovner.";
#[cfg(not(windows))]
const INTERNAL_PREFIX: &str = "ovner://";
const INSTANCE_PORT: u16 = 47893;
const MAGIC: &str = "OVNER-1";
const TICK: Duration = Duration::from_secs(1);
/// Jarak pemeriksaan tab tidur: cukup rapat supaya "N tab terakhir" dan "tidurkan setelah 30 detik
/// saat diminimalkan" tepat waktu; pemeriksaannya sendiri hanya membaca daftar tab (murah).
const SLEEP_CHECK: Duration = Duration::from_secs(5);
const DIAG_EVERY: Duration = Duration::from_secs(5 * 60);
const ZOOM_STEPS: &[u32] = &[25, 33, 50, 67, 75, 80, 90, 100, 110, 125, 150, 175, 200, 250, 300, 400, 500];

static DATA_DIR: OnceLock<PathBuf> = OnceLock::new();
/// Jumlah pemecahan tantangan Anubis yang sedang berjalan (maks. 2).
static ANUBIS_ACTIVE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn data_dir() -> &'static Path {
    DATA_DIR.get().map(PathBuf::as_path).unwrap_or(Path::new("."))
}

/// Catatan di `<data>/ovner.log` (lihat logging.rs: kategori, tingkat, riwayat 5 × 1 MB).
pub fn log(msg: &str) {
    logging::log(msg);
}

// ---------------------------------------------------------------------------
// Alamat

/// Lokasi kira-kira komputer ini (lintang, bujur) dari alamat IP publik, sekali per sesi.
fn my_location() -> Option<(f64, f64)> {
    static LOC: std::sync::Mutex<Option<Option<(f64, f64)>>> = std::sync::Mutex::new(None);
    if let Some(v) = *LOC.lock().unwrap() {
        return v;
    }
    let v = dlengine::get_text("https://ipwho.is/")
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| Some((v["latitude"].as_f64()?, v["longitude"].as_f64()?)));
    *LOC.lock().unwrap() = Some(v);
    v
}

/// Hapus berkas unduhan beserta sisa-sisanya (.ovnerpart mesin Ovner, .crdownload, dan
/// .part/.ytdl/potongan format yt-dlp). Dicoba ulang sebentar di latar karena pegangan berkas
/// bisa baru saja dilepas.
/// Catat laporan crash WebView2 terbaru (Crashpad) ke log, sekali saja per jalannya Ovner.
/// Berkas .dmp itu bisa dikirim untuk mencari penyebab mesin WebView2 mati.
fn log_crash_report() {
    static DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if DONE.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    let dir = data_dir().join("WebView2").join("EBWebView").join("Crashpad").join("reports");
    let newest = std::fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path(), e.metadata().ok()?.len())))
        .max_by_key(|(t, _, _)| *t);
    match newest {
        Some((t, p, len)) if t.elapsed().map_or(false, |e| e.as_secs() < 300) => log(&format!("laporan crash WebView2: {} ({} KB)", p.display(), len / 1024)),
        _ => log(&format!("laporan crash WebView2: tidak ada yang baru di {}", dir.display())),
    }
}

/// Kunci alamat PDF yang dipelajari: host + path (tanpa query), huruf kecil.
fn pdf_key(url: &str) -> String {
    let u = url.split(['?', '#']).next().unwrap_or("").to_ascii_lowercase();
    u.split_once("://").map(|(_, r)| r.to_string()).unwrap_or(u)
}

/// Path unduhan yang belum dipakai: berkasnya maupun sisa `.ovnerpart`/`.crdownload`-nya
/// belum ada (dua unduhan tidak menulis ke berkas yang sama).
fn free_download_path(path: &Path) -> PathBuf {
    let used = |p: &Path| {
        let s = p.display().to_string();
        p.exists() || ["ovnerpart", "crdownload", "ovnerrace0", "ovnerrace1"].iter().any(|e| Path::new(&format!("{s}.{e}")).exists())
    };
    if !used(path) {
        return path.to_path_buf();
    }
    let stem = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let ext = path.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    for n in 1..1000 {
        let p = path.with_file_name(format!("{stem} ({n}){ext}"));
        if !used(&p) {
            return p;
        }
    }
    path.to_path_buf()
}

/// Jalur untuk unduhan WebView2 yang dipindah ke folder kategori. WebView2 hanya menjamin nama
/// unik di folder asalnya; di folder kategori (mis. Downloads\Programs) berkas bernama sama bisa
/// sudah ada dari unduhan sebelumnya, dan unduhan langsung gagal "0.0 MB diterima".
#[allow(dead_code)]
fn unique_sorted_path(s: &Settings, path: &str) -> String {
    let placed = sorted_download_path(s, Path::new(path));
    if placed.as_path() == Path::new(path) {
        return path.to_string();
    }
    free_download_path(&placed).display().to_string()
}

/// Situs yang berkasnya dibuat/dilayani skrip halaman (service worker, kunci sesi): alamat
/// unduhannya tidak bisa diminta ulang dari luar, jadi selalu diunduh WebView2.
fn engine_unsafe_host(url: &str) -> bool {
    const HOSTS: [&str; 4] = ["web.telegram.org", "web.whatsapp.com", "mail.google.com", "outlook.office.com"];
    host_of(url).is_some_and(|h| HOSTS.iter().any(|x| h == *x || h.ends_with(&format!(".{x}"))))
}

/// Jenis alamat unduhan untuk log: berkas dibuat halaman (blob/data) atau dari server.
fn dl_source_kind(url: &str) -> &'static str {
    if url.starts_with("blob:") {
        "dibuat halaman (blob)"
    } else if url.starts_with("data:") {
        "dibuat halaman (data)"
    } else if url.starts_with("https://") || url.starts_with("http://") {
        "dari server"
    } else {
        "lain"
    }
}

/// Penjelasan singkat galat jaringan untuk log.
fn net_hint(e: &str) -> &'static str {
    if e.contains("0x800C0019") || e.to_lowercase().contains("certificate") {
        "sertifikat ditolak: biasanya jaringan kantor masih meminta login (FortiGate)"
    } else {
        "jaringan belum siap"
    }
}

/// Pemetaan proses per tab boleh dipakai? Penanda `.proses-tab` yang tertinggal berarti Ovner
/// mati (bukan keluar normal) saat menunggu jawaban WebView2. Baru setelah 2 kali di versi yang
/// sama fitur ini dimatikan; versi baru mencobanya lagi. (Dulu: sekali saja, selamanya, dan
/// keluar normal untuk update pun terhitung, sehingga fitur ini mati sejak 0.8.30.)
fn frames_mapping_allowed(dir: &Path, version: &str) -> bool {
    let sentinel = dir.join(".proses-tab");
    let dead = dir.join(".proses-tab-mati");
    let (ver, mut strikes) = std::fs::read_to_string(&dead)
        .ok()
        .and_then(|t| t.trim().split_once(';').map(|(v, n)| (v.to_string(), n.parse::<u32>().unwrap_or(2))))
        .unwrap_or_default();
    if ver != version {
        strikes = 0;
        let _ = std::fs::remove_file(&dead);
    }
    if sentinel.exists() {
        let _ = std::fs::remove_file(&sentinel);
        strikes += 1;
        let _ = std::fs::write(&dead, format!("{version};{strikes}"));
        log(&format!("[tab] PERINGATAN: Ovner tertutup saat meminta data proses tab ({strikes}× di versi ini)"));
    }
    if strikes >= 2 {
        log("[tab] pemetaan proses per tab dimatikan untuk versi ini (2× tertutup saat memintanya)");
        return false;
    }
    true
}

/// Jenis berkas yang bisa menjalankan kode atau menyembunyikan program (dipakai untuk
/// konfirmasi Simpan/Buang dari situs yang tidak tepercaya).
pub fn risky_extension(ext: &str) -> bool {
    const RISKY: [&str; 44] = [
        "exe", "msi", "msix", "msixbundle", "appx", "appxbundle", "bat", "cmd", "com", "cpl", "dll", "hta", "jar", "js", "jse", "lnk", "msc", "msp",
        "ps1", "psm1", "psd1", "reg", "scr", "sys", "vb", "vbe", "vbs", "wsf", "wsh", "pif", "application", "inf", "iso", "img", "vhd", "vhdx",
        "zip", "7z", "rar", "cab", "apk", "docm", "xlsm", "pptm",
    ];
    let e = ext.trim_start_matches('.').to_ascii_lowercase();
    RISKY.contains(&e.as_str())
}

fn delete_download_files(path: &str) {
    let p = PathBuf::from(path);
    if path.is_empty() {
        return;
    }
    std::thread::spawn(move || {
        let (Some(dir), Some(name)) = (p.parent().map(Path::to_path_buf), p.file_name().map(|n| n.to_string_lossy().to_string())) else { return };
        let stem = p.file_stem().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        for _ in 0..10 {
            let mut left = false;
            for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                let n = e.file_name().to_string_lossy().to_string();
                let ours = n == name
                    || n == format!("{name}.ovnerpart")
                    || n == format!("{name}.crdownload")
                    || n.starts_with(&format!("{name}.ovnerrace"))
                    || (!stem.is_empty() && n.starts_with(&format!("{stem}.")) && (n.ends_with(".part") || n.ends_with(".ytdl") || n.contains(".part-Frag") || n.contains(".temp.") || {
                        // Potongan format yt-dlp: "judul [id].f137.mp4".
                        let rest = &n[stem.len() + 1..];
                        rest.starts_with('f') && rest[1..].split('.').next().is_some_and(|x| !x.is_empty() && x.chars().all(|c| c.is_ascii_digit() || c == '-'))
                    }));
                if ours && e.path().is_file() && std::fs::remove_file(e.path()).is_err() {
                    left = true;
                }
            }
            if !left {
                return;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    });
}

/// Kirim `{"<kind>": data}` ke halaman internal Ovner lewat pesan WebView2 (lihat
/// win::post_text); bila tidak bisa (Linux), panggil `fallback` sebagai skrip.
fn post_page(wv: &WebView, kind: &str, data: &str, fallback: &str) {
    if !win::post_text(wv, &format!("{{\"{kind}\":{data}}}")) {
        let _ = wv.evaluate_script(&format!("{fallback}({data})"));
    }
}

/// Jarak dua titik di bumi (km).
fn haversine_km(a1: f64, o1: f64, a2: f64, o2: f64) -> f64 {
    let (p1, p2) = (a1.to_radians(), a2.to_radians());
    let (dp, dl) = ((a2 - a1).to_radians(), (o2 - o1).to_radians());
    let h = (dp / 2.0).sin().powi(2) + p1.cos() * p2.cos() * (dl / 2.0).sin().powi(2);
    6371.0 * 2.0 * h.sqrt().asin()
}

fn internal_url(name: &str) -> String {
    format!("{INTERNAL_PREFIX}{name}/")
}

/// Nama halaman internal ("newtab", "settings", ...) bila alamat ini halaman Ovner.
fn internal_page(url: &str) -> Option<&str> {
    url.strip_prefix(INTERNAL_PREFIX).and_then(|rest| rest.split('/').next()).filter(|n| !n.is_empty())
}

fn is_newtab(url: &str) -> bool {
    url.is_empty() || internal_page(url) == Some("newtab") || url == "about:blank"
}

fn is_local_host(host: &str) -> bool {
    host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.parse::<std::net::Ipv4Addr>().is_ok_and(|ip| ip.is_private() || ip.is_loopback() || ip.is_link_local())
}

/// Teks dari kolom alamat menjadi URL: !bang, alamat apa adanya, domain diberi https://,
/// alamat lokal diberi http://, selain itu dicari dengan mesin pencari. None bila teks bukan
/// alamat dan pencarian dimatikan ("No Search").
fn to_url(text: &str, settings: &Settings) -> Option<String> {
    let t = text.trim();
    let lower = t.to_ascii_lowercase();
    if lower.starts_with("ovner://") {
        return Some(internal_url(lower.trim_start_matches("ovner://").trim_end_matches('/')));
    }
    if ["http://", "https://", "file://", "about:", "edge://", "view-source:"].iter().any(|p| lower.starts_with(p)) {
        return Some(t.to_string());
    }
    if let Some(u) = shields::expand_bang(t, settings) {
        return Some(u);
    }
    let search = |q: &str| (!settings.no_search).then(|| settings.search_url(q));
    if t.contains(char::is_whitespace) || t.is_empty() {
        return search(t);
    }
    let host = lower.split(['/', '?', '#']).next().unwrap_or("");
    let host_no_port = host.rsplit_once(':').map(|(h, p)| if p.chars().all(|c| c.is_ascii_digit()) { h } else { host }).unwrap_or(host);
    if is_local_host(host_no_port) {
        return Some(format!("http://{t}"));
    }
    let looks_like_domain = host_no_port.contains('.')
        && !host_no_port.starts_with('.')
        && !host_no_port.ends_with('.')
        && host_no_port.rsplit('.').next().is_some_and(|tld| tld.len() >= 2 && tld.chars().all(|c| c.is_ascii_alphabetic()));
    if looks_like_domain || host_no_port.parse::<std::net::Ipv4Addr>().is_ok() {
        Some(format!("https://{t}"))
    } else if settings.no_search && !host_no_port.is_empty() && !host_no_port.contains('/') {
        // No Search: kata tunggal dianggap nama situs.
        Some(format!("https://{t}.com"))
    } else {
        search(t)
    }
}

/// Alamat yang ditampilkan di kolom alamat.
fn display_url(url: &str) -> String {
    if is_newtab(url) {
        String::new()
    } else if let Some(name) = internal_page(url) {
        format!("ovner://{name}")
    } else {
        // Nama domain internasional ditampilkan sebagai punycode (perlindungan dari alamat
        // tiruan yang hurufnya mirip, seperti ungoogled-chromium).
        url::Url::parse(url).map(|u| u.to_string()).unwrap_or_else(|_| url.to_string())
    }
}

/// Tab yang meninggalkan sisa memori besar di proses lain saat ditutup: video/YouTube, yang
/// memutar suara, atau yang prosesnya sendiri sudah besar (>250 MB).
fn is_heavy_tab(t: &Tab) -> bool {
    let Some(wv) = &t.webview else { return false };
    playing_audio(wv) || video::is_youtube(&t.url) || video::is_video_page(&t.url) || (t.proc_pid != 0 && t.proc_shared <= 1 && t.proc_ram > 250 * 1_048_576)
}

/// Baris pembuka log setiap kali Ovner mulai: versi, lingkungan, setelan yang berbeda dari
/// bawaan, perpindahan versi, dan (di latar) versi alat video.
static STARTUP_LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn log_start_header(exe: &Path, portable: bool, tray: bool, s: &Settings) {
    let ver = update::display_version();
    log(&format!("[sistem] ==== Ovner {ver} mulai (portabel: {portable}, terpasang: {}, tray: {tray}) ====", install::is_installed_copy(exe) || install::is_machine_copy(exe)));
    let (total, avail) = win::mem_status().unwrap_or((0, 0));
    log(&format!(
        "[sistem] {} · WebView2 {} · CPU {} ({} inti logis) · RAM {} MB, tersedia {} MB",
        win::os_version(),
        wry::webview_version().unwrap_or_else(|_| "?".into()),
        win::cpu_name(),
        std::thread::available_parallelism().map(|n| n.get()).unwrap_or(0),
        total / 1_048_576,
        avail / 1_048_576
    ));
    log(&format!("[sistem] exe: {} · data: {}", exe.display(), data_dir().display()));
    let nd = s.non_default();
    log(&format!("[sistem] setelan berbeda dari bawaan ({}): {}", nd.len(), nd.join("; ")));
    let mark = data_dir().join("last-version.txt");
    let before = std::fs::read_to_string(&mark).unwrap_or_default().trim().to_string();
    if before != ver {
        log(&format!("[sistem] versi berganti: {} → {ver}", if before.is_empty() { "(pertama kali dicatat)" } else { &before }));
        let _ = std::fs::write(&mark, &ver);
    }
    // Versi alat video: menjalankan yt-dlp/ffmpeg butuh waktu dan CPU, jadi paling sering sekali
    // sehari (di latar); selebihnya dibaca dari catatan terakhir.
    let data = data_dir().to_path_buf();
    let cache = data.join("tools").join("versions.txt");
    let fresh = std::fs::metadata(&cache).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|d| d.as_secs() < 86_400);
    if fresh {
        log(&format!("[sistem] alat video (dicek < 1 hari lalu): {}", std::fs::read_to_string(&cache).unwrap_or_default().trim()));
    } else {
        std::thread::spawn(move || {
            let v = video::tool_versions(&data).join(" · ");
            log(&format!("[sistem] alat video: {v}"));
            if data.join("tools").is_dir() {
                let _ = std::fs::write(&cache, &v);
            }
        });
    }
}

/// Folder unduhan yang benar-benar dipakai: kosong di Pengaturan = Downloads Windows.
fn download_dir_of(s: &Settings) -> PathBuf {
    if s.download_dir.trim().is_empty() {
        std::env::var_os("USERPROFILE").map(|h| PathBuf::from(h).join("Downloads")).unwrap_or_else(|| data_dir().to_path_buf())
    } else {
        PathBuf::from(s.download_dir.trim())
    }
}

/// Jenis berkas untuk label di daftar unduhan.
fn file_kind(path: &str) -> &'static str {
    let ext = Path::new(path).extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "mp4" | "mkv" | "webm" | "mov" | "avi" | "m4v" | "flv" | "wmv" | "ts" | "3gp" => "video",
        "mp3" | "m4a" | "aac" | "opus" | "ogg" | "flac" | "wav" | "wma" => "audio",
        "srt" | "vtt" | "ass" | "ssa" | "sub" => "subtitle",
        "pdf" | "doc" | "docx" | "xls" | "xlsx" | "xlsm" | "csv" | "ppt" | "pptx" | "txt" | "rtf" | "odt" | "ods" | "md" => "doc",
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp" | "svg" | "ico" | "heic" | "avif" | "tif" | "tiff" => "image",
        "zip" | "rar" | "7z" | "tar" | "gz" | "bz2" | "xz" | "iso" | "cab" => "archive",
        "exe" | "msi" | "msix" | "appx" | "bat" | "cmd" | "apk" => "program",
        "" => "",
        _ => "other",
    }
}

/// Subfolder jenis berkas (Video, Documents, …) hanya dibuat di folder Downloads bawaan
/// Windows. Lokasi yang dipilih sendiri (Pengaturan, "Save as", dialog video) dipakai apa adanya.
fn sort_downloads_here(s: &Settings, dir: &Path) -> bool {
    if !s.dl_box_v2 || !s.download_dir.trim().is_empty() {
        return false;
    }
    let norm = |p: &Path| p.to_string_lossy().trim_end_matches(['\\', '/']).to_lowercase();
    norm(dir) == norm(&download_dir_of(s)) || win::downloads_dir().is_some_and(|d| norm(dir) == norm(&d))
}

fn sorted_download_path(s: &Settings, path: &Path) -> PathBuf {
    match path.parent() {
        Some(d) if sort_downloads_here(s, d) => dlengine::categorized(path),
        _ => path.to_path_buf(),
    }
}

/// Berkas video (untuk tombol "Ambil subtitle (.srt)").
fn is_video_file(path: &str) -> bool {
    let ext = Path::new(path).extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    matches!(ext.as_str(), "mp4" | "mkv" | "webm" | "mov" | "m4v" | "avi" | "ts")
}

fn host_of(url: &str) -> Option<String> {
    url::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_string))
}

/// Dua alamat seasal (skema, host, port sama). Tidak memakai `Url::origin()` supaya alamat
/// `blob:` bersarang dari halaman tidak bisa memicu rekursi dalam.
fn same_origin(a: &str, b: &str) -> bool {
    match (url::Url::parse(a), url::Url::parse(b)) {
        (Ok(a), Ok(b)) => a.scheme() == b.scheme() && a.host_str() == b.host_str() && a.port_or_known_default() == b.port_or_known_default(),
        _ => false,
    }
}

/// https:// untuk alamat http:// publik (pengaturan "Naikkan ke HTTPS").
fn upgrade_https(url: &str) -> Option<String> {
    let rest = url.strip_prefix("http://")?;
    let host = rest.split(['/', ':', '?', '#']).next().unwrap_or("");
    if host.is_empty() || is_local_host(host) || url.starts_with(INTERNAL_PREFIX) {
        return None;
    }
    Some(format!("https://{rest}"))
}

// ---------------------------------------------------------------------------
// Kejadian

enum Remote {
    Show,
    /// `ovner --new-window`: buka jendela Ovner baru.
    NewWindow,
    Open(String),
    Exit,
}

/// Pengambilan subtitle YouTube lewat halaman (lihat video::page_subs_js).
struct PageSubs {
    tab: u64,
    nonce: String,
    vid: String,
    lang: String,
    auto: bool,
    /// Berkas .srt tujuan (Spec::page_srt).
    path: PathBuf,
    polls: u32,
    max: u32,
    /// Tab sementara yang dibuka di belakang khusus untuk ini (ditutup lagi setelahnya).
    temp: bool,
    /// Tombol "Coba unduh subtitle lagi": spec dan berkas video yang menunggu hasilnya.
    retry: Option<(video::Spec, PathBuf)>,
}

enum UserEvent {
    /// Pesan dari toolbar/daftar tab jendela nomor `.0`.
    Toolbar(u32, String),
    /// Pesan dari halaman tab: (tab, alamat dokumen pengirim, isi). Alamat None = dibuat Ovner
    /// sendiri (mis. Ctrl+J yang ditangkap WebView2), bukan oleh halaman.
    Content(u64, Option<String>, String),
    Title(u64, String),
    PageLoad(u64, PageLoadEvent, String),
    /// Jendela baru diminta halaman tab `opener`.
    NewTab(u64, String),
    Navigate(u64, String),
    /// Navigasi ulang dengan JavaScript dinyalakan/dimatikan (shields per situs).
    ScriptNav(u64, String, bool),
    /// Proses WebView2 tab ini crash/macet.
    ProcFailed(u64, win::ProcFail, String),
    /// Hasil CDP Performance.getMetrics untuk satu tab (JSON).
    TabMetrics(u64, String),
    /// Sampel pemakaian semua proses dari thread pemantau (tiap detik).
    Usage(Vec<usage::ProcStat>),
    /// Proses halaman WebView2 dan bingkai utama yang dilayaninya: (pid, [frame id]).
    RendererFrames(Vec<(u32, Vec<u32>)>),
    /// Jawaban tantangan Anubis (anti-bot Startpage dan situs lain) dari pemecah native.
    Anubis(u64, String),
    /// Kejadian DevTools dari tab yang sedang direkam: (tab, nama, JSON).
    Problem(u64, String, String),
    /// Daftar cookie situs (Network.getCookies) yang harus dihapus: (domain dasar, JSON).
    DeleteCookies(u64, String, String),
    /// Pop-up window.open sudah dibuat sebagai WebView: jadikan tab.
    PopupReady,
    /// Codec yang sedang diputar tab YouTube aktif jendela `.0` (JSON dari getStatsForNerds).
    CodecNow(u32, String),
    /// Panel unduhan bawaan WebView2 sempat terbuka di tab ini: tampilkan Download box v2.
    DlDialog(u64),
    /// Halaman meminta jendelanya ditutup (window.close).
    ScriptClose(u64),
    /// Hasil uji diagnostik di latar.
    /// Detak --self-test (tiap 300 ms).
    CiTick,
    /// Hasil ExecuteScript untuk --self-test.
    CiEval(String),
    /// Ekstensi selesai dimuat WebView2: (folder, (id, nama) / alasan gagal).
    ExtLoaded(String, Result<(String, String), String>),
    /// Ekstensi dari Web Store selesai diunduh/dipasang: (id, folder / alasan gagal).
    ExtInstalled(String, Result<String, String>),
    /// Berkas .crx untuk disimpan: (id, isi / alasan gagal).
    ExtCrx(String, Result<Vec<u8>, String>),
    /// Penangkap media: video/audio yang dimuat tab.
    Media(u64, win::MediaHit),
    /// Halaman tab mendapat fokus (panel toolbar ditutup).
    TabFocus(u64),
    /// Item menu klik kanan Ovner dipilih: (tab, perintah, sasaran).
    Ctx(u64, String, Value),
    /// Langkah lihat sumber halaman: (tab, alamat, langkah, data).
    Source(u64, String, u8, String),
    /// Langkah tangkapan layar: (tab, langkah, jawaban DevTools).
    Shot(u64, u8, String),
    /// Hasil terjemahan satu kelompok: (tab, nomor terjemahan, kelompok, hasil).
    Translated(u64, u64, u64, Result<(Vec<String>, Option<String>), String>),
    /// Hasil terjemahan teks yang dipilih.
    TrSel(u64, Value),
    /// Hasil suara/daftar suara baca keras untuk toolbar (nama fungsi, data).
    TtsResult(&'static str, Value),
    /// Hasil uji fitur (Diagnostik); true = kelompok terakhir.
    DiagItems(Vec<Value>, bool),
    /// Tabel setelan dari "Uji semua fitur".
    DiagRows(Vec<Value>),
    /// Ikon situs hasil unduhan untuk bookmark (host, isi berkas).
    IconFetched(String, Vec<u8>),
    /// Navigasi halaman utama selesai (berhasil?, kode galat WebView2).
    NavDone(u64, bool, i32),
    /// Alamat http:// di tab ini baru saja dinaikkan ke https.
    Upgraded(u64, String),
    EngineReady(Vec<u8>),
    UpdateReady(String),
    UpdateInfo(String),
    Menu(String),
    /// Tab terakhir jendela nomor `.0` ditutup: tutup jendela itu seperti tombol X.
    CloseWindow(u32),
    /// Ikon situs (PNG) tab ini berubah.
    Favicon(u64, Vec<u8>),
    /// Alamat tab berubah (juga tanpa memuat ulang, mis. pindah video di YouTube).
    UrlChanged(u64, String, bool),
    Download(u64, win::DlEvent),
    /// Hasil uji server untuk unduhan yang ditahan: (id unduhan, tab, permintaan, ukuran/galat).
    DlProbe(u64, u64, dlengine::Request, String, Result<u64, String>),
    /// Kabar dari mesin unduh Ovner.
    DlUpdate(u64, dlengine::Update),
    /// Koneksi kedua untuk PDF (WinHTTP): kemajuan / hasil.
    PdfRace(u64, RaceMsg),
    /// Unduhan WebView2 yang macet diambil alih koneksi Ovner: cookie halaman sudah didapat.
    DlRescue(u64, String),
    /// Kemajuan (byte) / hasil pengambilalihan itu.
    DlRescueProgress(u64, u64),
    DlRescueDone(u64, Result<(u64, String), String>),
    /// Info server unduhan (host, IP, negara, kota, jarak).
    DlServer(u64, Value),
    /// Kabar unduhan video (yt-dlp).
    Video(u64, video::Event),
    /// Hasil "Coba unduh subtitle lagi" untuk unduhan `.0`.
    VideoSubs(u64, Result<String, String>),
    /// Hasil "Ambil subtitle (.srt) dari video": unduhan (0 = dari menu), berkas, hasil.
    SubsExtracted(u64, PathBuf, Result<String, String>),
    /// Hasil skrip subtitle di halaman YouTube untuk unduhan `.0` (JSON dari ExecuteScript).
    PageSubs(u64, String),
    /// Saatnya memeriksa lagi skrip subtitle unduhan `.0`.
    PageSubsPoll(u64),
    /// Statistik pemutaran YouTube dari tab `.0` (JSON dari ExecuteScript).
    YtStats(u64, String),
    VideoJob(u64, video::Job),
    /// Hasil penelusuran format video (nomor penelusuran, data dialog).
    VideoInfo(u64, Result<Value, String>),
    TrayClick,
    Remote(Remote),
}

// ---------------------------------------------------------------------------
// Tab

struct Tab {
    id: u64,
    webview: Option<WebView>,
    url: String,
    title: String,
    loading: bool,
    private: bool,
    zoom: u32,
    suspended: bool,
    /// Kapan tab ini terakhir aktif (dipakai untuk menidurkan tab).
    last_active: Instant,
    /// Tab ini pernah dibuka/dilihat pengguna. Tab yang dibuka di belakang (Ctrl+klik) dan belum
    /// pernah dilihat tidak ikut aturan "N tab terakhir", hanya aturan menit.
    viewed: bool,
    /// Penjaga tab membengkak sudah memberi tahu untuk ukuran ini (MB); dikosongkan saat tidur.
    bloat_noted: u64,
    /// Kapan tab dibangunkan/dibuat (lama memuat dicatat saat navigasi pertama selesai).
    woke_at: Option<Instant>,
    blocked: Rc<Cell<u32>>,
    page: Rc<RefCell<String>>,
    cos_exceptions: HashSet<String>,
    generichide: bool,
    /// Alamat http:// yang sengaja diketik pengguna: tidak dinaikkan ke https.
    allow_http: Rc<RefCell<Option<String>>>,
    /// Alamat http:// asli yang terakhir dinaikkan ke https (untuk kembali bila gagal).
    upgraded_from: Option<String>,
    /// Kata kunci pencarian di halaman riwayat.
    page_query: String,
    /// JavaScript menyala untuk navigasi berikutnya di tab ini.
    scripts_on: Rc<Cell<bool>>,
    /// Generasi skrip halaman saat tab ini dibangun (dibangun ulang bila setelan berubah).
    script_gen: u64,
    /// Pemakaian tab dari protokol DevTools: memori JavaScript (byte) dan persen CPU.
    js_heap: u64,
    tab_cpu: f64,
    perf_prev: Option<(f64, Instant)>,
    perf_on: bool,
    /// Sejak kapan tab ini ditinggal sambil memutar media (setelan "berhenti setelah N menit").
    media_hidden_at: Option<Instant>,
    /// ID bingkai utama WebView2 (untuk mencocokkan proses halaman seperti Task Manager Windows).
    frame_id: Option<u32>,
    /// Proses halaman tab ini: pid, RAM (private working set), CPU, dan jumlah tab yang berbagi.
    proc_pid: u32,
    proc_ram: u64,
    proc_cpu: f64,
    proc_shared: usize,
    /// Formulir di halaman ini sedang diisi (jangan ditidurkan).
    form_dirty: bool,
    /// Beberapa alamat terakhir tab ini (untuk mencocokkan login yang dikirim sebelum pindah halaman).
    recent_urls: Vec<String>,
    /// Dibuka situs lewat window.open (boleh ditutup lewat window.close).
    popup: bool,
    /// Tab pop-up yang hanya memicu unduhan (halamannya kosong): ditutup saat unduhannya
    /// selesai, seperti Chrome.
    close_after_dl: bool,
    /// Tab pembuka pop-up ini (0 = bukan pop-up) dan kapan pop-up dibuat. Selama pop-up masih
    /// muda, pembukanya tidak ditangguhkan/ditidurkan: banyak situs (ChatGPT, Gemini, Claude,
    /// pdf24) membuka pop-up kosong dulu, lalu menyiapkan berkas di tab pembuka.
    opener: u64,
    popup_at: Option<Instant>,
    /// Pop-up kosong yang tidak menjadi halaman/unduhan sudah dicatat di log.
    popup_warned: bool,
    /// Sejak kapan tab ini tersembunyi (penangguhan ditunda `SUSPEND_DELAY`).
    hidden_at: Option<Instant>,
    /// Situs AI: "prefers-reduced-motion" sedang diemulasikan di tab ini (dikembalikan saat tab
    /// pindah ke situs lain), dan kapan tab ini terakhir dimuat ulang karena membengkak.
    ai_motion: bool,
    ai_reload_at: Option<Instant>,
    /// Halaman meminta pop-up ini ditutup (window.close) saat unduhannya baru mulai: WebView-nya
    /// tetap hidup sampai unduhan selesai, lalu ditutup.
    close_requested: Option<Instant>,
    /// Perekam masalah halaman menyala untuk tab ini.
    recording: bool,
    rec_hooked: bool,
    /// Unduhan WebView2 yang sedang berjalan dari tab ini: tab tidak boleh ditidurkan atau
    /// ditangguhkan (WebView2 membatalkan unduhannya, lalu mulai ulang).
    downloads_live: u32,
    /// Video/audio yang dimuat halaman ini (penangkap media).
    media: Vec<win::MediaHit>,
    /// Bahasa halaman (atribut lang / tebakan isi / hasil deteksi penerjemah).
    page_lang: String,
    /// Terjemahan halaman.
    tr: TrState,
}

/// Statistik penghemat tab (seperti Lifetime Stats TabWars), disimpan di tab-stats.json.
#[derive(Serialize, Deserialize, Default, Clone)]
struct TabStats {
    slept: u64,
    ram_freed: u64,
    duplicates: u64,
    sessions_saved: u64,
    restored: u64,
}

/// Sesi tersimpan (seperti "fleet" TabWars): sekumpulan tab bernama.
#[derive(Serialize, Deserialize, Clone)]
struct SavedSession {
    name: String,
    /// Detik sejak 1970.
    saved: u64,
    tabs: Vec<SessionTab>,
    /// Dibuat lewat "Pindahkan ke daftar" (seperti OneTab): item bisa dihapus begitu dibuka.
    #[serde(default)]
    list: bool,
}

#[derive(Serialize, Deserialize, Default)]
struct Session {
    tabs: Vec<SessionTab>,
    active: usize,
    /// Jendela Ovner lainnya (sejak 0.8.13).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    windows: Vec<SessionWindow>,
}

#[derive(Serialize, Deserialize, Default)]
struct SessionWindow {
    tabs: Vec<SessionTab>,
    active: usize,
}

#[derive(Serialize, Deserialize, Clone)]
struct SessionTab {
    url: String,
    title: String,
}

struct Menus {
    main: Menu,
    /// Submenu Bookmark di ☰: 4 item tetap, lalu daftar bookmark (diisi ulang tiap dibuka).
    bookmarks: Submenu,
    tab: Menu,
    tray: Menu,
}

struct App {
    window: Rc<Window>,
    toolbar: WebView,
    /// Pengukur cadangan untuk log diagnostik (pemantau utama berjalan di thread sendiri).
    sampler: usage::Sampler,
    /// Proses halaman → frame id utama (dari GetProcessExtendedInfos).
    renderer_frames: Vec<(u32, Vec<u32>)>,
    frames_pending: bool,
    frames_at: Instant,
    /// Pemetaan proses per tab boleh dipakai (mati otomatis bila pernah membuat Ovner tertutup).
    frames_ok: bool,
    tab_stats: TabStats,
    /// Catatan masalah halaman yang direkam (ringkas, paling banyak 400 baris).
    problems: Vec<String>,
    sessions: Vec<SavedSession>,
    stats: Vec<usage::ProcStat>,
    stats_at: Instant,
    /// Port proxy anti-blokir (bila menyala).
    antiblock_port: Option<u16>,
    /// Galat pembuatan environment WebView2 sendiri (diagnostik).
    env_error: Option<String>,
    /// Kapan ikon bookmark yang belum ada diunduh berikutnya.
    icons_due: Option<Instant>,
    icons_tried: HashSet<String>,
    /// Ovner harus keluar (bukan buka ulang), mis. setelah dihapus dari Pengaturan.
    quit_requested: bool,
    /// Hasil uji diagnostik terakhir: nama → (berhasil, keterangan).
    diag: Vec<Value>,
    /// Tabel setelan dari "Uji semua fitur".
    diag_rows: Vec<Value>,
    /// Uji --self-test yang sedang berjalan.
    ci: Option<citest::CiRun>,
    /// "" = belum diuji, "berjalan", atau waktu selesai.
    diag_state: String,
    /// Daftar tab vertikal di kiri (bila dinyalakan).
    sidebar: Option<WebView>,
    toolbar_ready: bool,
    toolbar_h: f64,
    tabs: Vec<Tab>,
    active: usize,
    next_id: Rc<Cell<u64>>,
    /// Pop-up (window.open) yang sudah dibuat dan menunggu dijadikan tab.
    popups: Rc<RefCell<Vec<PopupTab>>>,
    closed: Vec<String>,
    settings: Rc<RefCell<Settings>>,
    blocker: Rc<RefCell<Blocker>>,
    store: Store,
    /// Brankas sandi (pengelola sandi Ovner).
    vault: vault::Vault,
    /// Unduhan (riwayat seperti brave://downloads) dan gelembung unduhan di kanan atas.
    downloads: Vec<Download>,
    dl_bubble: bool,
    /// Unduhan yang dikerjakan mesin unduh Ovner: id → (pekerjaan, tab asal).
    dl_jobs: HashMap<u64, (dlengine::Job, u64)>,
    /// Alamat yang harus diunduh WebView2 (mesin Ovner gagal sebelumnya).
    dl_skip: Rc<RefCell<HashSet<String>>>,
    dl_render_at: Instant,
    dl_page_at: Instant,
    dl_meta: HashMap<u64, DlMeta>,
    /// Sedang membuka ulang Ovner (setelah mesin WebView2 mati).
    restarting: bool,
    /// Buka ulang untuk memasang update (instalasi Program Files: minta izin admin).
    apply_update: bool,
    /// Unduhan yang dibatalkan saat masih menguji server.
    dl_cancelled: HashSet<u64>,
    /// Unduhan WebView2 yang dibatalkan paksa (WebView2 tidak menanggapi Cancel).
    dl_forced: HashSet<u64>,
    /// Pemeriksaan berkas program/arsip yang belum dipasangkan ke baris unduhan:
    /// (id pemeriksaan, tab, jalur berkas, ekstensi, asal, sejak).
    pending_confirms: Vec<(u64, u64, String, String, String, Instant)>,
    /// Unduhan WebView2 yang diambil alih koneksi Ovner karena macet (tanda batal).
    dl_rescue: HashMap<u64, Arc<std::sync::atomic::AtomicBool>>,
    /// Hasil koneksi cadangan yang menunggu WebView2 melepas berkasnya: (berkas sementara, byte, sejak).
    rescue_finish: HashMap<u64, (PathBuf, u64, Instant)>,
    /// Halaman mirip unduhan yang menunggu server: id → (tab, alamat, sejak).
    dl_waiting: HashMap<u64, (u64, String, Instant)>,
    /// Unduhan mesin Ovner yang dijeda sementara supaya PDF (satu koneksi) dapat seluruh
    /// bandwidth; dilanjutkan otomatis setelah PDF selesai.
    dl_yield: HashSet<u64>,
    /// Dilanjutkan sendiri oleh pengguna saat PDF berjalan: jangan dijeda lagi.
    dl_no_yield: HashSet<u64>,
    /// Mode efisiensi Windows (EcoQoS, prioritas rendah) sedang diterapkan ke proses Ovner.
    eco_on: bool,
    pdf_race: HashMap<u64, PdfRace>,
    /// Alamat (host/path) yang pernah menghasilkan PDF besar: jalur Ovner dimulai lebih awal.
    pdf_learned: HashSet<String>,
    /// Kotak "Bookmark ditambahkan" yang terbuka: (alamat, baru ditambahkan).
    bm_edit: Option<(String, bool)>,
    /// Folder bookmark yang sedang diedit (alamat yang sama bisa ada di beberapa folder).
    bm_edit_from: Option<String>,
    /// Folder terakhir yang dipilih di kotak bookmark (bookmark baru masuk ke sana).
    last_bm_folder: String,
    record_at: Instant,
    video_jobs: HashMap<u64, video::Job>,
    /// Stream yang tertangkap untuk dialog unduh video: alamat → header (Referer, Cookie, …).
    video_alt: HashMap<String, Vec<String>>,
    /// Sumber halaman yang ditampilkan di ovner://source (nomor, isi).
    sources: Vec<(u64, Value)>,
    source_seq: u64,
    tr_seq: u64,
    read_seq: u64,
    /// Tab yang sedang dibaca keras.
    reading: Option<u64>,
    /// Tinggi tambahan toolbar saat dropdown/gelembung terbuka (menutupi halaman).
    toolbar_over: f64,
    /// Tawaran simpan/perbarui sandi yang sedang ditampilkan: (alamat, pengguna, sandi, perbarui?).
    pw_offer: Option<(String, String, String, bool)>,
    web_context: WebContext,
    #[cfg(windows)]
    env: Option<webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Environment>,
    proxy: EventLoopProxy<UserEvent>,
    browser_args: String,
    update_ready: Option<String>,
    /// Pengguna meminta periksa update sendiri: begitu siap, langsung tawarkan pasang.
    update_prompt: bool,
    last_sleep_check: Instant,
    last_diag: Instant,
    /// Pengukuran tiap menit terakhir.
    last_metrics: Instant,
    /// Pemutaran YouTube yang terakhir dicatat per tab: (video|codec|resolusi, kapan).
    yt_seen: HashMap<u64, (String, Instant)>,
    last_render_key: String,
    /// Ikon terakhir yang dikirim ke toolbar (dikirim ulang hanya bila berubah).
    last_icons_key: String,
    /// Frame utama toolbar dan PID proses rendernya (untuk task manager).
    ui_frame: Option<u32>,
    ui_pids: Vec<u32>,
    /// Sampel RAM per menit (3 jam terakhir) untuk pemantau kebocoran.
    ram_watch: std::collections::VecDeque<metrics::Sample>,
    eco_prev_idle: HashSet<u32>,
    eco_logged: Option<Instant>,
    last_compact: Instant,
    next_bg_check: Option<Instant>,
    last_update_check: Instant,
    leak_warned: Option<Instant>,
    menus: Menus,
    menu_tab: Option<u64>,
    _tray: Option<TrayIcon>,
    lang: Lang,
    /// Kunci sesi untuk farbling.
    session_key: u64,
    /// Naik setiap setelan yang memengaruhi skrip halaman berubah.
    script_gen: u64,
    /// Tab yang tampil di sisi kanan (split view).
    split: Option<u64>,
    /// Cache CNAME bersama untuk semua tab.
    cname: Arc<Mutex<HashMap<String, Option<String>>>>,

    last_unresponsive: HashMap<u64, Instant>,
    extensions_loaded: bool,
    /// Mesin WebView2 dibuat dengan dukungan ekstensi (setelan saat Ovner mulai).
    ext_env: bool,
    /// Info manifest ekstensi terpasang (untuk tombol ekstensi di toolbar).
    ext_infos: Vec<extensions::Info>,
    /// Hasil memuat tiap folder: (id, nama) atau alasan gagal.
    ext_loaded: HashMap<String, Result<(String, String), String>>,
    /// Ekstensi Web Store yang sedang dipasang / galat terakhir (id, pesan).
    ext_busy: Option<String>,
    ext_err: Option<(String, String)>,
    /// Ekstensi baru dipasang tetapi mesin perlu dimulai ulang.
    ext_restart: bool,
    /// Panel ekstensi (popup / panel samping) di kanan jendela: (id ekstensi, WebView).
    ext_panel: Option<(String, WebView)>,
    /// Setelan codec YouTube diubah di panel tapi tab YouTube belum dimuat ulang.
    codec_dirty: bool,
    /// Perubahan codec dari halaman Pengaturan menunggu jeda ini (supaya beberapa klik beruntun
    /// hanya memuat ulang tab YouTube satu kali, bukan tiap klik).
    codec_apply_at: Option<Instant>,
    /// Tersembunyi di tray.
    in_tray: bool,
    /// Sedang dalam keadaan hemat (tray atau diminimalkan).
    background: bool,
    next_trim: Option<Instant>,
    /// Rapikan berikutnya diminta pengguna/diminimalkan (abaikan jarak dan syarat bertambah).
    trim_force: bool,
    /// Alasan tidur untuk panggilan sleep_tab berikutnya (dicatat di log).
    sleep_why: String,
    /// Kapan Ovner mulai (lama berjalan di log dan pengukuran).
    started: Instant,
    /// Tab video/berat baru saja ditutup atau ditidurkan: rapikan berikutnya boleh menyentuh
    /// proses GPU (buffer dekoder video) walau jendela terbuka.
    gpu_trim: bool,
    /// Rapikan RAM cerdas: status per proses dan penilaian hasil.
    trimmer: memtrim::Trimmer,
    /// RAM Windows sedang hampir habis (dengan histeresis) dan kapan terakhir bertindak.
    mem_low: bool,
    mem_low_at: Instant,
    /// Penjaga tab membengkak: kapan terakhir memeriksa, dan menunggu peta proses→tab.
    bloat_at: Instant,
    bloat_pending: bool,
    /// Pemberitahuan tab yang sedang dilihat memakai RAM besar: (id tab, MB).
    mem_note: Option<(u64, u64)>,
    /// Pilihan unduhan video yang meminta subtitle (untuk "Coba unduh subtitle lagi").
    video_specs: HashMap<u64, video::Spec>,
    /// Subtitle YouTube yang sedang diambil lewat halaman (per unduhan).
    page_subs: HashMap<u64, PageSubs>,
    find_open: bool,
    /// Nomor jendela yang sedang dipegang App. Jendela lain disimpan di `others` dan ditukar
    /// masuk (lihat `switch_to`) saat ada kejadian untuknya, sehingga semua fungsi tab tetap
    /// bekerja pada "jendela saat ini" tanpa diubah.
    win_no: u32,
    others: Vec<WinState>,
    next_win: u32,
    /// Jendela yang terakhir difokuskan pengguna (tujuan perintah dari tray/peluncuran ulang).
    focused_win: u32,
    /// Jendela yang menampilkan menu terakhir (pilihan menu berlaku untuk jendela itu).
    menu_win: Cell<u32>,
    /// Jendela baru yang menunggu dibuat (butuh target event loop).
    want_windows: Vec<WinRequest>,
    /// Sejak kapan jendela saat ini diminimalkan/di tray, dan apakah tabnya sudah ditangguhkan.
    bg_since: Option<Instant>,
    bg_suspended: bool,
    /// Urutan fokus jendela (paling baru di depan), untuk memilih jendela tujuan tab yang diseret.
    z_order: Vec<u32>,
    /// Proses halaman yang sedang dalam mode efisiensi karena semua tabnya tersembunyi.
    eco_pids: HashSet<u32>,
    eco_at: Instant,
    /// Dialog unduh video: nomor penelusuran terakhir dan jendelanya.
    video_req: u64,
    video_win: u32,
}

/// Bagian App yang berbeda untuk tiap jendela Ovner. Urutan field penting: tab, toolbar, dan
/// daftar tab dibuang lebih dulu daripada jendelanya.
struct WinState {
    tabs: Vec<Tab>,
    toolbar: WebView,
    sidebar: Option<WebView>,
    ext_panel: Option<(String, WebView)>,
    window: Rc<Window>,
    no: u32,
    toolbar_ready: bool,
    toolbar_h: f64,
    toolbar_over: f64,
    active: usize,
    split: Option<u64>,
    find_open: bool,
    last_render_key: String,
    last_icons_key: String,
    background: bool,
    bg_since: Option<Instant>,
    bg_suspended: bool,
}

/// Permintaan membuka jendela baru.
struct WinRequest {
    /// Tab yang dipindahkan ke jendela baru (kosong = satu tab baru).
    tabs: Vec<Tab>,
    active: usize,
    /// Tab baru pertama jendela ini privat.
    private: bool,
    /// Posisi layar (logis) jendela; None = bertingkat dari jendela saat ini.
    pos: Option<(f64, f64)>,
    maximized: bool,
    /// Jendela asal (tab dikembalikan ke sana bila jendela baru gagal dibuat).
    from: u32,
    /// Jadikan jendela aktif setelah dibuat (false untuk jendela yang dipulihkan saat mulai).
    focus: bool,
}

/// Bahan bersama pembuat WebView tab.
#[derive(Clone)]
struct TabEnv {
    /// Jendela induk saat WebView dibuat (lemah: tab bisa pindah jendela, jendela bisa ditutup).
    window: std::rc::Weak<Window>,
    settings: Rc<RefCell<Settings>>,
    blocker: Rc<RefCell<Blocker>>,
    proxy: EventLoopProxy<UserEvent>,
    session_key: u64,
    browser_args: String,
    #[cfg(windows)]
    env: Option<webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Environment>,
    cname: Arc<Mutex<HashMap<String, Option<String>>>>,
    dl_skip: Rc<RefCell<HashSet<String>>>,
    next_id: Rc<Cell<u64>>,
    popups: Rc<RefCell<Vec<PopupTab>>>,
}

/// Sel bersama milik satu tab (dipakai handler WebView-nya).
struct TabCells {
    id: u64,
    private: bool,
    blocked: Rc<Cell<u32>>,
    page: Rc<RefCell<String>>,
    allow_http: Rc<RefCell<Option<String>>>,
    scripts_on: Rc<Cell<bool>>,
}

impl TabCells {
    fn new(id: u64, private: bool) -> TabCells {
        TabCells {
            id,
            private,
            blocked: Rc::new(Cell::new(0)),
            page: Rc::new(RefCell::new(String::new())),
            allow_http: Rc::new(RefCell::new(None)),
            scripts_on: Rc::new(Cell::new(true)),
        }
    }
}

/// Pop-up yang dibuka situs lewat window.open dan sudah dibuat sebagai WebView (opener
/// tetap tersambung), menunggu dijadikan tab.
struct PopupTab {
    opener: u64,
    url: String,
    cells: TabCells,
    webview: WebView,
}

/// Buat WebView sebuah tab beserta semua handler-nya. `url` = None untuk pop-up yang akan
/// dinavigasi oleh WebView2 sendiri (window.open).
#[allow(unused_variables, unused_mut)]
fn build_tab_view(
    tenv: &TabEnv,
    cells: &TabCells,
    url: Option<&str>,
    rect: Rect,
    visible: bool,
    focused: bool,
    web_context: Option<&mut WebContext>,
) -> wry::Result<WebView> {
    let s = tenv.settings.borrow().clone();
    let (id, private) = (cells.id, cells.private);
    let (blocked, page) = (cells.blocked.clone(), cells.page.clone());
    if let Some(u) = url {
        *page.borrow_mut() = u.to_string();
    }
    let allow_http = cells.allow_http.clone();
    let scripts_on = cells.scripts_on.clone();
    scripts_on.set(true);
    #[allow(unused_mut)]
    let mut init = shields::page_scripts(&s, tenv.session_key, private);
    // Windows: `window.ipc` hanya untuk halaman internal Ovner (bisa dihapus/ditimpa), bukan untuk
    // situs dan iframe-nya.
    #[cfg(windows)]
    {
        init = format!(
            "if(location.href.startsWith({p:?})&&window.chrome&&window.chrome.webview){{Object.defineProperty(window,'ipc',{{value:Object.freeze({{postMessage:s=>window.chrome.webview.postMessage(s)}}),configurable:true,writable:true}});window.chrome.webview.addEventListener('message',e=>{{let m;try{{m=JSON.parse(e.data)}}catch(_){{return}}if(m&&m.page&&window.ovnerPage)window.ovnerPage(m.page)}})}}\n{init}",
            p = INTERNAL_PREFIX
        );
    }
    let p_ipc = tenv.proxy.clone();
    let p_title = tenv.proxy.clone();
    let p_load = tenv.proxy.clone();
    let p_nav = tenv.proxy.clone();
    let p_new = tenv.proxy.clone();
    let (nav_blocked, nav_page) = (blocked.clone(), page.clone());
    let nav_settings = tenv.settings.clone();
    let nav_blocker = tenv.blocker.clone();
    let (deny_perm, autoplay, popups_to_tabs) = (s.deny_sensitive_permissions, s.autoplay, s.popups_to_tabs);
    let popup_env = tenv.clone();

    let mut builder = match (private, web_context) {
        (false, Some(ctx)) => WebViewBuilder::new_with_web_context(ctx),
        (true, _) => WebViewBuilder::new().with_incognito(true),
        _ => WebViewBuilder::new(),
    };
    // Identitas (user agent + merek Sec-CH-UA) dipasang lewat DevTools sesudah WebView dibuat.
    // Bila alamat langsung dimuat saat dibuat, permintaan pertama masih memakai identitas asli
    // dan permintaan berikutnya identitas samaran: Startpage/Anubis menganggapnya "user-agent
    // switcher" (Access Temporarily Suspended, verifikasi gagal). Jadi alamat baru dimuat
    // setelah identitasnya terpasang.
    let ident_first = !shields::identity_overrides(&s, "Mozilla/5.0 Chrome/120.0.0.0 Edg/120.0.0.0").is_empty();
    // Pencegatan PDF (Fetch) juga harus aktif sebelum alamat pertama dimuat: tanpa itu, PDF yang
    // langsung dibuka di tab baru dari server yang cepat lolos dari aturan PDF (ditemukan oleh
    // uji --self-test 0.8.22).
    let pdf_on = s.pdf_download && !private;
    let ident_first = ident_first || pdf_on;
    if let Some(u) = url.filter(|_| !ident_first) {
        builder = builder.with_url(u);
    }
    builder = builder
        .with_bounds(rect)
        .with_visible(visible)
        .with_focused(focused)
        .with_hotkeys_zoom(true)
        .with_autoplay(autoplay)
        .with_devtools(s.devtools)
        .with_initialization_script(&init)
        .with_custom_protocol("ovner".into(), |_, req| serve_internal(req))
        .with_document_title_changed_handler(move |t| send(&p_title, UserEvent::Title(id, t)))
        .with_on_page_load_handler(move |ev, url| send(&p_load, UserEvent::PageLoad(id, ev, url)))
        .with_navigation_handler(move |url| {
            let s = nav_settings.borrow();
            // 1. Debounce dan de-AMP, 2. buang parameter pelacak, 3. naikkan ke HTTPS.
            let mut target = shields::rewrite_navigation(&url, &s);
            if s.strip_tracking_params {
                if let Some(t) = blocker::strip_tracking_params(target.as_deref().unwrap_or(&url)) {
                    target = Some(t);
                }
                // Aturan $removeparam dari daftar filter (AdGuard URL Tracking, uBO).
                if s.block_ads {
                    let cur = target.clone().unwrap_or_else(|| url.clone());
                    if let Some(t) = nav_blocker.borrow().check(&cur, &cur, "document").rewritten {
                        target = Some(t);
                    }
                }
            }
            if s.https_only && allow_http.borrow().as_deref() != Some(url.as_str()) {
                if let Some(up) = upgrade_https(target.as_deref().unwrap_or(&url)) {
                    send(&p_nav, UserEvent::Upgraded(id, target.clone().unwrap_or_else(|| url.clone())));
                    target = Some(up);
                }
            }
            if let Some(t) = target {
                // Untuk Rekam masalah: navigasi yang dibatalkan Ovner lalu diulang ke alamat lain.
                send(&p_nav, UserEvent::Problem(id, "ovner".into(), format!("OVNER-REWRITE {url} -> {t}")));
                send(&p_nav, UserEvent::Navigate(id, t));
                return false;
            }
            // 4. Blokir JavaScript per situs: setelan berlaku untuk navigasi berikutnya,
            //    jadi navigasi ini dibatalkan lalu diulang dengan setelan yang benar.
            let want = internal_page(&url).is_some() || s.scripts_allowed(&url);
            if want != scripts_on.get() {
                send(&p_nav, UserEvent::Problem(id, "ovner".into(), format!("OVNER-SCRIPTNAV js={want} {url}")));
                send(&p_nav, UserEvent::ScriptNav(id, url, want));
                return false;
            }
            send(&p_nav, UserEvent::Problem(id, "ovner".into(), format!("NAV {url}")));
            *nav_page.borrow_mut() = url;
            nav_blocked.set(0);
            true
        })
        .with_new_window_req_handler(move |url, features| {
            // Jendela kecil berukuran tertentu (login Google/Microsoft, pembayaran) dibiarkan
            // sebagai jendela sendiri, kecuali "pop-up jadi tab" dinyalakan.
            if features.size.is_some() && !popups_to_tabs {
                return NewWindowResponse::Allow;
            }
            // Pop-up dibuka sebagai tab Ovner yang tetap tersambung ke pembukanya
            // (window.opener / nilai kembali window.open), seperti Brave. Situs seperti Infor
            // Ming.le, OAuth, dan pembayaran bergantung pada sambungan ini; dulu tab baru dibuat
            // terpisah sehingga situs menunggu selamanya.
            #[cfg(windows)]
            if let Some(core) = make_popup(&popup_env, id, private, &url) {
                return NewWindowResponse::Create { webview: core };
            }
            send(&p_new, UserEvent::NewTab(id, url));
            NewWindowResponse::Deny
        })
        .with_permission_handler(move |kind| {
            if deny_perm && matches!(kind, PermissionKind::Camera | PermissionKind::Microphone | PermissionKind::Geolocation) {
                PermissionResponse::Deny
            } else {
                PermissionResponse::Default
            }
        });

    #[cfg(windows)]
    let builder = {
        use wry::WebViewBuilderExtWindows;
        let mut b = builder
            .with_additional_browser_args(tenv.browser_args.clone())
            .with_browser_accelerator_keys(true)
            .with_default_context_menus(true)
            .with_theme(wry_theme(&s.theme));
        if let Some(env) = &tenv.env {
            b = b.with_environment(env.clone());
        }
        b
    };

    // Linux: saluran IPC wry (window.ipc). Windows: lihat win::on_message di bawah.
    #[cfg(not(windows))]
    let builder = {
        let p_ipc = p_ipc.clone();
        builder.with_ipc_handler(move |req| send(&p_ipc, UserEvent::Content(id, Some(req.uri().to_string()), req.body().clone())))
    };
    let parent = tenv.window.upgrade().ok_or(wry::Error::MessageSender)?;
    let wv = builder.build_as_child(&*parent)?;
    #[cfg(windows)]
    win::on_message(&wv, move |source, body| send(&p_ipc, UserEvent::Content(id, Some(source), body)));
    win::tune_webview(&wv, &s);
    for (method, params) in shields::identity_overrides(&s, &win::user_agent(&wv)) {
        win::cdp(&wv, method, &params);
    }
    if let Some(u) = url.filter(|_| ident_first && !pdf_on) {
        let _ = wv.load_url(u);
    }
    #[cfg(windows)]
    {
        let ctx = netfilter::FilterCtx {
            blocker: tenv.blocker.clone(),
            settings: tenv.settings.clone(),
            blocked: blocked.clone(),
            page: page.clone(),
            cname: tenv.cname.clone(),
        };
        netfilter::attach_scriptlets(&wv, ctx.clone());
        if let Err(e) = netfilter::attach(&wv, ctx) {
            log(&format!("pemblokir tidak terpasang: {e}"));
        }
        let p_done = tenv.proxy.clone();
        netfilter::on_navigation_completed(&wv, move |ok, status| send(&p_done, UserEvent::NavDone(id, ok, status)));
    }
    let p_fail = tenv.proxy.clone();
    win::on_process_failed(&wv, move |k, d| send(&p_fail, UserEvent::ProcFailed(id, k, d)));
    {
        let p_src = tenv.proxy.clone();
        win::on_source_changed(&wv, move |url, new_doc| send(&p_src, UserEvent::UrlChanged(id, url, new_doc)));
    }
    let p_close = tenv.proxy.clone();
    win::on_window_close(&wv, move || send(&p_close, UserEvent::ScriptClose(id)));
    // Penangkap media (unduh video seperti IDM), fokus halaman (tutup panel toolbar), dan item
    // menu klik kanan Ovner.
    if s.video_sniff {
        let p_media = tenv.proxy.clone();
        win::on_media(&wv, move |hit| send(&p_media, UserEvent::Media(id, hit)));
    }
    {
        let p_focus = tenv.proxy.clone();
        win::on_focus(&wv, move || send(&p_focus, UserEvent::TabFocus(id)));
        let en = i18n::resolve(&s.language).code() == "en";
        let p_ctx = tenv.proxy.clone();
        win::context_menu(&wv, move |info| extras::ctx_items(en, info), move |cmd, info| send(&p_ctx, UserEvent::Ctx(id, cmd.to_string(), info.clone())));
    }
    // Panel unduhan bawaan WebView2 tidak pernah ditampilkan: selalu Download box v2 Ovner.
    {
        let p_dlg = tenv.proxy.clone();
        win::on_download_dialog(&wv, move || send(&p_dlg, UserEvent::DlDialog(id)));
        let p_j = tenv.proxy.clone();
        win::on_ctrl_j(&wv, move || send(&p_j, UserEvent::Content(id, None, r#"{"t":"key","k":"downloads"}"#.into())));
    }
    let p_dl = tenv.proxy.clone();
    let (dl_settings, dl_skip) = (tenv.settings.clone(), tenv.dl_skip.clone());
    // PDF besar langsung diunduh (setelan "pdf_download"): dibaca Ovner dari respons yang sudah
    // ada, bukan lewat unduhan WebView2 (lihat win::pdf_downloads).
    if pdf_on {
        let st = tenv.settings.clone();
        let p_pdf = tenv.proxy.clone();
        win::pdf_downloads(
            &wv,
            move |url, len, name| {
                let s = st.borrow();
                // PDF di komputer sendiri (file://, dari Explorer atau "Buka di sini") selalu dibuka
                // di penampil: tidak ada yang perlu diunduh.
                if !(url.starts_with("http://") || url.starts_with("https://")) {
                    return None;
                }
                // Daftar situs → ukuran dari server → setelan "ukuran tidak diketahui".
                let host = host_of(url).unwrap_or_default();
                let measure = match s.pdf_action(&host, len) {
                    settings::PdfAction::Show => {
                        let why = if settings::host_in(&s.pdf_show_sites, &host) {
                            "situs di daftar \"PDF selalu ditampilkan\"".to_string()
                        } else if let Some(l) = len {
                            format!("{} KB, di bawah batas {} MB", l / 1024, s.pdf_download_mb)
                        } else {
                            "setelan \"selalu tampilkan\"".into()
                        };
                        log(&format!("[pdf] PDF ditampilkan seperti aslinya ({why}): {url}"));
                        return None;
                    }
                    settings::PdfAction::Download => None,
                    settings::PdfAction::Measure(n) => Some(n),
                };
                let dir = download_dir_of(&s);
                let _ = std::fs::create_dir_all(&dir);
                let path = dir.join(name);
                let path = sorted_download_path(&s, &path);
                Some((free_download_path(&path).display().to_string(), measure))
            },
            move |ev| send(&p_pdf, UserEvent::Download(id, ev)),
            {
                let first = url.map(str::to_string);
                let p_first = tenv.proxy.clone();
                move || {
                    if let Some(u) = first {
                        send(&p_first, UserEvent::Navigate(id, u));
                    }
                }
            },
        );
    }
    win::on_download(
        &wv,
        move |ev| send(&p_dl, UserEvent::Download(id, ev)),
        move |url, total| {
            // Mesin unduh Ovner hanya untuk berkas besar dari http(s) biasa.
            let s = dl_settings.borrow();
            s.dl_engine
                && !engine_unsafe_host(url)
                && total >= s.dl_min_mb as i64 * 1_048_576
                && total > 0
                && (url.starts_with("https://") || url.starts_with("http://"))
                && !dl_skip.borrow().contains(url)
        },
        {
            let st = tenv.settings.clone();
            move |path| unique_sorted_path(&st.borrow(), path)
        },
    );
    {
        let st = tenv.settings.clone();
        let p_sc = tenv.proxy.clone();
        let top = page.clone();
        win::on_save_check(
            &wv,
            move |origin| {
                let s = st.borrow();
                // Berkas dari bingkai terisolasi (Gemini: "blob:null/…") tidak punya asal: pakai
                // halaman tab tempat tombol unduh diklik.
                let opaque = origin.is_empty() || origin == "null" || origin.starts_with("blob:null") || origin.starts_with("data:");
                settings::dl_trusted(&s.dl_trusted_sites, origin) || (opaque && settings::dl_trusted(&s.dl_trusted_sites, &top.borrow()))
            },
            move |ev| send(&p_sc, UserEvent::Download(id, ev)),
        );
    }
    if !private {
        let p_icon = tenv.proxy.clone();
        win::on_favicon(&wv, move |png| send(&p_icon, UserEvent::Favicon(id, png)));
    }
    Ok(wv)
}

/// Buat WebView pop-up (tanpa alamat: WebView2 menavigasikannya sendiri) untuk window.open.
#[cfg(windows)]
fn make_popup(tenv: &TabEnv, opener: u64, private: bool, url: &str) -> Option<webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2> {
    use wry::WebViewExtWindows;
    // Harus memakai environment yang sama dengan pembukanya.
    tenv.env.as_ref()?;
    let id = tenv.next_id.get() + 1;
    tenv.next_id.set(id);
    let cells = TabCells::new(id, private);
    *cells.page.borrow_mut() = url.to_string();
    let parent = tenv.window.upgrade()?;
    let size: LogicalSize<f64> = parent.inner_size().to_logical(parent.scale_factor());
    let rect = Rect { position: WLogicalPosition::new(0.0, 0.0).into(), size: WLogicalSize::new(size.width.max(1.0), size.height.max(1.0)).into() };
    match build_tab_view(tenv, &cells, None, rect, false, false, None) {
        Ok(wv) => {
            let core = wv.webview();
            tenv.popups.borrow_mut().push(PopupTab { opener, url: url.to_string(), cells, webview: wv });
            send(&tenv.proxy, UserEvent::PopupReady);
            Some(core)
        }
        Err(e) => {
            log(&format!("pop-up gagal dibuat sebagai tab: {e}"));
            None
        }
    }
}

/// Domain dasar (kompas.com, bpjsketenagakerjaan.go.id) untuk mengelompokkan subdomain.
fn netfilter_base_domain(host: &str) -> String {
    shields::base_domain(host)
}

fn send(proxy: &EventLoopProxy<UserEvent>, e: UserEvent) {
    let _ = proxy.send_event(e);
}

/// CSS font tampilan Ovner yang sedang dipilih (@font-face + --ovner-font).
static UI_FONT_CSS: std::sync::RwLock<String> = std::sync::RwLock::new(String::new());

fn set_ui_font(key: &str) {
    *UI_FONT_CSS.write().unwrap() = fonts::ui_css(key);
}

/// Halaman Ovner dengan font tampilan yang dipilih.
fn with_font(html: &str) -> String {
    let css = UI_FONT_CSS.read().unwrap().clone();
    if css.is_empty() {
        return html.to_string();
    }
    html.replacen("</head>", &format!("<style id=\"ovner-font\">{css}</style></head>", ), 1)
}

/// Skrip untuk mengganti font tampilan di halaman Ovner yang sudah terbuka.
fn font_js() -> String {
    let css = serde_json::to_string(&*UI_FONT_CSS.read().unwrap()).unwrap_or_default();
    format!("(function(c){{let s=document.getElementById('ovner-font');if(!s){{s=document.createElement('style');s.id='ovner-font';document.head.append(s)}}s.textContent=c}})({css})")
}

fn html_response(html: &'static str) -> wry::http::Response<Cow<'static, [u8]>> {
    wry::http::Response::builder().header("Content-Type", "text/html; charset=utf-8").body(Cow::Owned(with_font(html).into_bytes())).unwrap()
}

fn page_response(html: &str) -> wry::http::Response<Cow<'static, [u8]>> {
    let full = with_font(&html.replace("<link rel=\"stylesheet\" href=\"ovner://page/page.css\">", &format!("<style>{PAGE_CSS}</style>")));
    wry::http::Response::builder().header("Content-Type", "text/html; charset=utf-8").body(Cow::Owned(full.into_bytes())).unwrap()
}

/// Penyaji halaman internal `ovner://<nama>/`.
fn serve_internal(req: wry::http::Request<Vec<u8>>) -> wry::http::Response<Cow<'static, [u8]>> {
    let uri = req.uri().to_string();
    let name = uri.strip_prefix("ovner://").and_then(|r| r.split('/').next()).unwrap_or("");
    match name {
        "newtab" => html_response(NEWTAB_HTML),
        "settings" => page_response(SETTINGS_HTML),
        "history" => page_response(HISTORY_HTML),
        "bookmarks" => page_response(BOOKMARKS_HTML),
        "tasks" => page_response(TASKS_HTML),
        "setup" => page_response(SETUP_HTML),
        "https" => page_response(HTTPS_HTML),
        "passwords" => page_response(PASSWORDS_HTML),
        "diagnostics" => page_response(DIAGNOSTICS_HTML),
        "sessions" => page_response(SESSIONS_HTML),
        "downloads" => page_response(DOWNLOADS_HTML),
        "source" => page_response(extras::SOURCE_HTML),
        _ => wry::http::Response::builder().status(404).body(Cow::Borrowed(&b"Tidak ada"[..])).unwrap(),
    }
}

/// Tab sedang memutar suara (video/musik).
fn playing_audio(wv: &WebView) -> bool {
    #[cfg(windows)]
    {
        netfilter::is_playing_audio(wv)
    }
    #[cfg(not(windows))]
    {
        let _ = wv;
        false
    }
}

/// Jeda semua video/musik di halaman (termasuk iframe yang bisa dijangkau).
fn pause_media(wv: &WebView) {
    let _ = wv.evaluate_script(
        "(function(){const p=(d)=>{try{d.querySelectorAll('video,audio').forEach(m=>{try{m.pause()}catch(e){}});\
         d.querySelectorAll('iframe').forEach(f=>{try{p(f.contentDocument)}catch(e){}})}catch(e){}};p(document)})()",
    );
}

fn set_memory_low(wv: &WebView, low: bool) {
    #[cfg(windows)]
    {
        use wry::{MemoryUsageLevel, WebViewExtWindows};
        let _ = wv.set_memory_usage_level(if low { MemoryUsageLevel::Low } else { MemoryUsageLevel::Normal });
    }
    #[cfg(not(windows))]
    let _ = (wv, low);
}

/// Teks aman untuk menu Windows: "&" berarti huruf pintas, jadi digandakan; judul panjang dipotong.
fn menu_label(text: &str) -> String {
    let mut t: String = text.trim().chars().take(70).collect();
    if text.trim().chars().count() > 70 {
        t.push('…');
    }
    if t.is_empty() {
        t.push('—');
    }
    if cfg!(windows) {
        t.replace('&', "&&")
    } else {
        t
    }
}

/// Buat toolbar (WebView atas) untuk jendela nomor `no`.
fn build_toolbar(
    window: &Window,
    web_context: &mut WebContext,
    proxy: &EventLoopProxy<UserEvent>,
    no: u32,
    args: &str,
    theme: &str,
    #[cfg(windows)] env: Option<&webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Environment>,
) -> wry::Result<WebView> {
    let p = proxy.clone();
    let size: LogicalSize<f64> = window.inner_size().to_logical(window.scale_factor());
    let b = WebViewBuilder::new_with_web_context(web_context)
        .with_html(with_font(TOOLBAR_HTML))
        .with_bounds(Rect { position: WLogicalPosition::new(0.0, 0.0).into(), size: WLogicalSize::new(size.width.max(1.0), 77.0).into() })
        .with_hotkeys_zoom(false)
        .with_devtools(cfg!(debug_assertions))
        .with_ipc_handler(move |req| send(&p, UserEvent::Toolbar(no, req.body().clone())));
    #[cfg(windows)]
    let b = {
        use wry::WebViewBuilderExtWindows;
        let mut b = b
            .with_additional_browser_args(args.to_string())
            .with_browser_accelerator_keys(false)
            .with_default_context_menus(false)
            .with_theme(wry_theme(theme));
        if let Some(env) = env {
            b = b.with_environment(env.clone());
        }
        b
    };
    #[cfg(not(windows))]
    let _ = (args, theme);
    b.build_as_child(window)
}

/// Buat jendela utama Ovner (tanpa isi).
fn build_window(target: &EventLoopWindowTarget<UserEvent>, theme: &str, visible: bool, maximized: bool, size: (f64, f64), pos: Option<(f64, f64)>) -> Result<Window, String> {
    let mut b = WindowBuilder::new()
        .with_title("Ovner")
        .with_inner_size(LogicalSize::new(size.0, size.1))
        .with_min_inner_size(LogicalSize::new(480.0, 320.0))
        .with_maximized(maximized)
        .with_visible(visible)
        .with_theme(match theme {
            "light" => Some(tao::window::Theme::Light),
            "dark" => Some(tao::window::Theme::Dark),
            _ => None,
        })
        .with_window_icon(Icon::from_rgba(icon::rgba(64), 64, 64).ok());
    if let Some((x, y)) = pos {
        b = b.with_position(tao::dpi::LogicalPosition::new(x, y));
    }
    b.build(target).map_err(|e| e.to_string())
}

fn build_menus(lang: Lang) -> Menus {
    let item = |id: &str, key: &str| MenuItem::with_id(id, t(lang, key), true, None);
    let main = Menu::new();
    let bookmarks = Submenu::new(t(lang, "m.bookmarks_menu"), true);
    let _ = bookmarks.append_items(&[
        &item("bookmark", "m.bookmark"),
        &item("bookmark-bar", "m.bookmark_bar"),
        &item("bookmarks", "m.bookmarks"),
        &item("import", "m.import"),
        &PredefinedMenuItem::separator(),
    ]);
    let zoom = Submenu::new(t(lang, "m.zoom"), true);
    let _ = zoom.append_items(&[&item("zoom-out", "m.zoom_out"), &item("zoom-reset", "m.zoom_reset"), &item("zoom-in", "m.zoom_in")]);
    let tools = Submenu::new(t(lang, "m.tools"), true);
    let _ = tools.append_items(&[
        &item("tasks", "m.tasks"),
        &item("sessions", "m.sessions"),
        &item("sleep-all", "m.sleep_all"),
        &item("sub-extract", "m.sub_extract"),
        &item("close-duplicates", "m.close_duplicates"),
        &item("trim", "m.trim"),
        &PredefinedMenuItem::separator(),
        &item("pick", "m.pick"),
        &item("filters", "m.filters"),
        &item("clear", "m.clear"),
        &item("data", "m.data"),
        &item("devtools", "m.devtools"),
        &PredefinedMenuItem::separator(),
        &item("diagnostics", "m.diagnostics"),
    ]);
    let _ = main.append_items(&[
        &item("newtab", "m.newtab"),
        &item("private", "m.private"),
        &item("new-window", "m.new_window"),
        &item("new-private-window", "m.new_private_window"),
        &item("merge-windows", "m.merge_windows"),
        &item("reopen", "m.reopen"),
        &item("new-identity", "m.new_identity"),
        &PredefinedMenuItem::separator(),
        &bookmarks,
        &item("history", "m.history"),
        &item("passwords", "m.passwords"),
        &item("downloads", "m.downloads"),
        &PredefinedMenuItem::separator(),
        &zoom,
        &item("print", "m.print"),
        &item("findbar", "m.find"),
        &item("split", "m.split"),
        &tools,
        &PredefinedMenuItem::separator(),
        &item("settings", "m.settings"),
        &item("check-update", "m.check_update"),
        &item("about", "m.about"),
        &item("hide", "m.hide"),
        &item("quit", "m.quit"),
    ]);
    let tab = Menu::new();
    let _ = tab.append_items(&[
        &item("tab-reload", "tm.reload"),
        &item("tab-duplicate", "tm.duplicate"),
        &item("tab-sleep", "tm.sleep"),
        &item("tab-split", "tm.split"),
        &item("tab-new-window", "tm.new_window"),
        &PredefinedMenuItem::separator(),
        &item("copy-urls", "tm.copy_urls"),
        &item("close-duplicates", "m.close_duplicates"),
        &item("tab-close", "tm.close"),
        &item("tab-close-others", "tm.close_others"),
    ]);
    let tray = Menu::new();
    let _ = tray.append_items(&[&item("show", "tray.show"), &item("newtab", "tray.newtab"), &item("new-window", "tray.new_window"), &PredefinedMenuItem::separator(), &item("quit", "m.quit")]);
    Menus { main, bookmarks, tab, tray }
}

impl App {
    fn toolbar_rect(&self) -> Rect {
        let size: LogicalSize<f64> = self.window.inner_size().to_logical(self.window.scale_factor());
        // Saat dropdown alamat/gelembung terbuka, toolbar memanjang menutupi bagian atas
        // halaman (overlay), tanpa menggeser halaman.
        let h = (self.toolbar_h + self.toolbar_over).min(size.height.max(1.0));
        Rect { position: WLogicalPosition::new(0.0, 0.0).into(), size: WLogicalSize::new(size.width.max(1.0), h).into() }
    }

    fn side_w(&self) -> f64 {
        if self.sidebar.is_some() {
            SIDEBAR_W
        } else {
            0.0
        }
    }

    fn content_rect(&self) -> Rect {
        let size: LogicalSize<f64> = self.window.inner_size().to_logical(self.window.scale_factor());
        let x = self.side_w();
        let right = if self.ext_panel.is_some() { EXT_PANEL_W.min((size.width - x) / 2.0) } else { 0.0 };
        Rect {
            position: WLogicalPosition::new(x, self.toolbar_h).into(),
            size: WLogicalSize::new((size.width - x - right).max(1.0), (size.height - self.toolbar_h).max(1.0)).into(),
        }
    }

    /// Panel ekstensi di kanan jendela (lebar seperti panel samping Chrome).
    fn ext_panel_rect(&self) -> Rect {
        let size: LogicalSize<f64> = self.window.inner_size().to_logical(self.window.scale_factor());
        let w = EXT_PANEL_W.min((size.width - self.side_w()) / 2.0);
        Rect {
            position: WLogicalPosition::new((size.width - w).max(0.0), self.toolbar_h).into(),
            size: WLogicalSize::new(w.max(1.0), (size.height - self.toolbar_h).max(1.0)).into(),
        }
    }

    fn sidebar_rect(&self) -> Rect {
        let size: LogicalSize<f64> = self.window.inner_size().to_logical(self.window.scale_factor());
        Rect {
            position: WLogicalPosition::new(0.0, self.toolbar_h).into(),
            size: WLogicalSize::new(SIDEBAR_W, (size.height - self.toolbar_h).max(1.0)).into(),
        }
    }

    // ---- Ekstensi Chrome (lihat extensions.rs) ----

    /// WebView tab biasa (bukan privat) untuk perintah profil WebView2.
    fn profile_webview(&self) -> Option<&WebView> {
        self.all_tabs().filter(|t| !t.private).find_map(|t| t.webview.as_ref())
    }

    fn refresh_ext_infos(&mut self) {
        let dirs = self.settings.borrow().extension_dirs.clone();
        self.ext_infos = dirs.iter().filter_map(|d| extensions::info(Path::new(d), data_dir())).collect();
        for i in &mut self.ext_infos {
            if i.id.is_empty() {
                if let Some(Ok((id, _))) = self.ext_loaded.get(&i.dir) {
                    i.id = id.clone();
                }
            }
        }
    }

    fn ext_state(&self) -> Value {
        let s = self.settings.borrow();
        let store = self.tabs.get(self.active).and_then(|t| extensions::store_id(&t.url)).map(|id| {
            json!({
                "id": id,
                "installed": self.ext_infos.iter().any(|i| i.id == id),
                "busy": self.ext_busy.as_deref() == Some(id.as_str()),
                "err": self.ext_err.as_ref().filter(|(e, _)| *e == id).map(|(_, m)| m.clone()),
            })
        });
        let items: Vec<Value> = self
            .ext_infos
            .iter()
            .map(|i| {
                let st = self.ext_loaded.get(&i.dir);
                json!({
                    "id": i.id, "name": i.name, "version": i.version, "icon": i.icon, "kind": i.kind,
                    "panel": !i.panel.is_empty(), "loaded": matches!(st, Some(Ok(_))),
                    "err": st.and_then(|r| r.as_ref().err()).cloned(), "store": i.store, "dir": i.dir, "perms": i.perms,
                    "open": !i.id.is_empty() && self.ext_panel.as_ref().is_some_and(|(id, _)| *id == i.id),
                })
            })
            .collect();
        json!({
            "items": items,
            "store": store,
            "restart": self.ext_restart || (s.extensions_enabled && !self.ext_env && !s.extension_dirs.is_empty()),
        })
    }

    /// Pasang ekstensi dari Chrome Web Store (`url` = sumber .crx lain, untuk uji). `save_only`:
    /// hanya simpan berkas .crx-nya ke folder unduhan (untuk dibagikan/diperiksa kodenya).
    fn ext_install(&mut self, id: &str, url: Option<String>, save_only: bool) {
        if !extensions::is_id(id) || self.ext_busy.is_some() {
            return;
        }
        self.ext_busy = Some(id.to_string());
        self.ext_err = None;
        let src = url.clone().unwrap_or_else(|| extensions::crx_url(id, &wry::webview_version().unwrap_or_default()));
        log(&format!("[ekstensi] {} {id}: unduh {}", if save_only { "simpan .crx" } else { "memasang" }, display_url(&src)));
        let (p, data, id2) = (self.proxy.clone(), data_dir().to_path_buf(), id.to_string());
        std::thread::spawn(move || {
            let crx = extensions::download_from(&src);
            if save_only {
                send(&p, UserEvent::ExtCrx(id2, crx));
                return;
            }
            let r = crx.and_then(|c| {
                log(&format!("[ekstensi] {id2}: .crx diterima {} KB, mengekstrak…", c.len() / 1024));
                extensions::install_crx(&data, &id2, &c)
            });
            send(&p, UserEvent::ExtInstalled(id2, r.map(|d| d.display().to_string())));
        });
        self.last_render_key.clear();
        self.render();
    }

    fn on_ext_installed(&mut self, id: String, r: Result<String, String>) {
        self.ext_busy = None;
        match r {
            Err(e) => {
                log(&format!("[ekstensi] GALAT: {id} gagal dipasang: {e}"));
                self.ext_err = Some((id, e));
            }
            Ok(dir) => {
                {
                    let mut s = self.settings.borrow_mut();
                    if !s.extension_dirs.contains(&dir) {
                        s.extension_dirs.push(dir.clone());
                    }
                    s.extensions_enabled = true;
                    s.save(data_dir());
                }
                self.ext_loaded.remove(&dir);
                let mut loading = false;
                if self.ext_env {
                    if let Some(wv) = self.profile_webview() {
                        let p = self.proxy.clone();
                        win::load_extensions(wv, std::slice::from_ref(&dir), move |d, r| send(&p, UserEvent::ExtLoaded(d, r)));
                        loading = true;
                    }
                    self.extensions_loaded = true;
                } else {
                    self.ext_restart = true;
                }
                log(&format!("[ekstensi] terpasang: {id} di {dir}{}", if loading { "" } else { " (aktif setelah Ovner dimulai ulang)" }));
                self.refresh_ext_infos();
            }
        }
        self.each_window(|a| {
            a.last_render_key.clear();
            a.render();
        });
    }

    /// Berkas .crx diterima untuk disimpan: taruh di folder unduhan (tampil di daftar unduhan).
    fn on_ext_crx(&mut self, id: String, r: Result<Vec<u8>, String>) {
        self.ext_busy = None;
        match r {
            Err(e) => {
                log(&format!("[ekstensi] GALAT: .crx {id} gagal diunduh: {e}"));
                self.ext_err = Some((id, e));
            }
            Ok(bytes) => {
                let (name, ver) = self.ext_infos.iter().find(|i| i.id == id).map(|i| (i.name.clone(), i.version.clone())).unwrap_or_else(|| (id.clone(), String::new()));
                let clean: String = name.chars().map(|c| if "\\/:*?\"<>|".contains(c) || c.is_control() { ' ' } else { c }).collect();
                let file = format!("{} {ver}", clean.split_whitespace().collect::<Vec<_>>().join(" ")).trim().to_string() + ".crx";
                self.save_file_download(&file, &bytes, &extensions::crx_url(&id, ""));
                log(&format!("[ekstensi] .crx disimpan: {file} ({} KB) di folder unduhan", bytes.len() / 1024));
            }
        }
        self.each_window(|a| {
            a.last_render_key.clear();
            a.render();
        });
    }

    fn on_ext_loaded(&mut self, dir: String, r: Result<(String, String), String>) {
        match &r {
            Ok((id, name)) => log(&format!("[ekstensi] dimuat: {name} ({id})")),
            Err(e) => log(&format!("[ekstensi] GALAT: {dir} gagal dimuat: {e}")),
        }
        self.ext_loaded.insert(dir, r);
        self.refresh_ext_infos();
        self.each_window(|a| {
            a.last_render_key.clear();
            a.render();
        });
    }

    /// Buka (atau tutup bila sudah terbuka) popup/panel samping ekstensi di kanan jendela.
    fn ext_open(&mut self, id: &str) {
        if self.ext_panel.as_ref().is_some_and(|(cur, _)| cur == id) {
            self.ext_close();
            return;
        }
        let Some(info) = self.ext_infos.iter().find(|i| i.id == id && !i.panel.is_empty()).cloned() else { return };
        self.ext_panel = None;
        let url = extensions::ext_url(id, &info.panel);
        let theme = self.settings.borrow().theme.clone();
        let rect = {
            // Hitung posisi seolah panel sudah terbuka.
            let size: LogicalSize<f64> = self.window.inner_size().to_logical(self.window.scale_factor());
            let w = EXT_PANEL_W.min((size.width - self.side_w()) / 2.0);
            Rect { position: WLogicalPosition::new((size.width - w).max(0.0), self.toolbar_h).into(), size: WLogicalSize::new(w.max(1.0), (size.height - self.toolbar_h).max(1.0)).into() }
        };
        let b = WebViewBuilder::new_with_web_context(&mut self.web_context).with_url(&url).with_bounds(rect).with_devtools(true);
        #[cfg(windows)]
        let b = {
            use wry::WebViewBuilderExtWindows;
            let mut b = b.with_additional_browser_args(self.browser_args.clone()).with_theme(wry_theme(&theme));
            if let Some(env) = &self.env {
                b = b.with_environment(env.clone());
            }
            b
        };
        #[cfg(not(windows))]
        let _ = theme;
        match b.build_as_child(&*self.window) {
            Ok(w) => {
                log(&format!("[ekstensi] {} dibuka: {} ({url})", if info.kind == "side" { "panel samping" } else { "popup" }, info.name));
                self.ext_panel = Some((id.to_string(), w));
            }
            Err(e) => log(&format!("[ekstensi] GALAT: panel {} gagal dibuat: {e}", info.name)),
        }
        self.layout();
        self.last_render_key.clear();
        self.render();
    }

    fn ext_close(&mut self) {
        if self.ext_panel.take().is_some() {
            self.layout();
            self.last_render_key.clear();
            self.render();
        }
    }

    fn ext_remove(&mut self, dir: &str) {
        let info = self.ext_infos.iter().find(|i| i.dir == dir).cloned();
        let id = info.as_ref().map(|i| i.id.clone()).filter(|x| !x.is_empty()).or_else(|| self.ext_loaded.get(dir).and_then(|r| r.as_ref().ok()).map(|(id, _)| id.clone()));
        if let Some(id) = &id {
            if self.ext_panel.as_ref().is_some_and(|(cur, _)| cur == id) {
                self.ext_close();
            }
            if let Some(wv) = self.profile_webview() {
                win::remove_extension(wv, id);
            }
        }
        {
            let mut s = self.settings.borrow_mut();
            s.extension_dirs.retain(|d| d != dir);
            s.save(data_dir());
        }
        if Path::new(dir).starts_with(extensions::root(data_dir())) {
            let _ = std::fs::remove_dir_all(dir);
        }
        self.ext_loaded.remove(dir);
        log(&format!("[ekstensi] dihapus: {}", info.map(|i| i.name).unwrap_or_else(|| dir.to_string())));
        self.refresh_ext_infos();
        self.last_render_key.clear();
        self.render();
    }

    /// Buat/buang daftar tab vertikal sesuai setelan.
    fn ensure_sidebar(&mut self) {
        let want = self.settings.borrow().vertical_tabs;
        if !want {
            self.sidebar = None;
            return;
        }
        if self.sidebar.is_some() {
            return;
        }
        let p = self.proxy.clone();
        let no = self.win_no;
        let theme = self.settings.borrow().theme.clone();
        let rect = self.sidebar_rect();
        let b = WebViewBuilder::new_with_web_context(&mut self.web_context)
            .with_html(with_font(SIDEBAR_HTML))
            .with_bounds(rect)
            .with_hotkeys_zoom(false)
            .with_devtools(cfg!(debug_assertions))
            .with_ipc_handler(move |req| send(&p, UserEvent::Toolbar(no, req.body().clone())));
        #[cfg(windows)]
        let b = {
            use wry::WebViewBuilderExtWindows;
            let mut b = b
                .with_additional_browser_args(self.browser_args.clone())
                .with_browser_accelerator_keys(false)
                .with_default_context_menus(false)
                .with_theme(wry_theme(&theme));
            if let Some(env) = &self.env {
                b = b.with_environment(env.clone());
            }
            b
        };
        #[cfg(not(windows))]
        let _ = theme;
        match b.build_as_child(&*self.window) {
            Ok(w) => self.sidebar = Some(w),
            Err(e) => log(&format!("tab vertikal gagal dibuat: {e}")),
        }
        self.last_render_key.clear();
    }

    /// Terapkan ulang semua setelan (setelah preset dipilih).
    fn apply_all_settings(&mut self) {
        let s = self.settings.borrow().clone();
        start_filter_update(self.proxy.clone(), s);
        self.script_gen += 1;
        self.each_window(|a| {
            a.rebuild_shown();
            a.ensure_sidebar();
            a.layout();
            a.last_render_key.clear();
            a.render();
        });
        self.refresh_pages("settings");
        self.last_render_key.clear();
        self.render();
    }

    fn tab_index(&self, id: u64) -> Option<usize> {
        self.tabs.iter().position(|t| t.id == id)
    }

    fn new_tab_struct(&mut self, url: &str, title: &str, private: bool) -> Tab {
        let id = self.next_id.get() + 1;
        self.next_id.set(id);
        Tab {
            id,
            webview: None,
            url: url.to_string(),
            title: title.to_string(),
            loading: false,
            private,
            zoom: self.settings.borrow().default_zoom,
            suspended: false,
            last_active: Instant::now(),
            viewed: false,
            bloat_noted: 0,
            woke_at: None,
            blocked: Rc::new(Cell::new(0)),
            page: Rc::new(RefCell::new(String::new())),
            cos_exceptions: HashSet::new(),
            generichide: false,
            allow_http: Rc::new(RefCell::new(None)),
            upgraded_from: None,
            page_query: String::new(),
            scripts_on: Rc::new(Cell::new(true)),
            script_gen: 0,
            js_heap: 0,
            tab_cpu: 0.0,
            perf_prev: None,
            perf_on: false,
            media_hidden_at: None,
            frame_id: None,
            proc_pid: 0,
            proc_ram: 0,
            proc_cpu: 0.0,
            proc_shared: 0,
            form_dirty: false,
            recent_urls: Vec::new(),
            popup: false,
            close_after_dl: false,
            opener: 0,
            popup_at: None,
            popup_warned: false,
            hidden_at: None,
            ai_motion: false,
            ai_reload_at: None,
            close_requested: None,
            recording: false,
            rec_hooked: false,
            downloads_live: 0,
            media: Vec::new(),
            page_lang: String::new(),
            tr: TrState::default(),
        }
    }

    fn newtab_url(&self) -> String {
        if self.settings.borrow().newtab == "blank" {
            "about:blank".into()
        } else {
            internal_url("newtab")
        }
    }

    /// Kotak untuk tab `i`: penuh, atau separuh kiri/kanan saat split view.
    fn rect_for(&self, i: usize) -> Rect {
        let r = self.rect_for_raw(i);
        if !self.settings.borrow().letterboxing {
            return r;
        }
        let (pos, size): (WLogicalPosition<f64>, WLogicalSize<f64>) = (r.position.to_logical(1.0), r.size.to_logical(1.0));
        let (dx, dy, w, h) = shields::letterbox(size.width, size.height);
        Rect { position: WLogicalPosition::new(pos.x + dx, pos.y + dy).into(), size: WLogicalSize::new(w, h).into() }
    }

    fn rect_for_raw(&self, i: usize) -> Rect {
        let full = self.content_rect();
        let Some(partner) = self.split.and_then(|id| self.tab_index(id)) else { return full };
        if i != self.active && i != partner {
            return full;
        }
        let size: LogicalSize<f64> = self.window.inner_size().to_logical(self.window.scale_factor());
        let half = (size.width / 2.0).floor();
        let h = (size.height - self.toolbar_h).max(1.0);
        if i == partner {
            Rect { position: WLogicalPosition::new(half + 1.0, self.toolbar_h).into(), size: WLogicalSize::new((size.width - half - 1.0).max(1.0), h).into() }
        } else {
            Rect { position: WLogicalPosition::new(0.0, self.toolbar_h).into(), size: WLogicalSize::new(half.max(1.0), h).into() }
        }
    }

    /// Tab `i` sedang tampil (aktif atau pasangan split).
    fn is_shown(&self, i: usize) -> bool {
        i == self.active || self.split.is_some_and(|id| self.tabs.get(i).is_some_and(|t| t.id == id))
    }

    /// Buat WebView untuk tab `i` (tab baru atau tab yang dibangunkan).
    /// Bahan bersama untuk membuat WebView tab (juga dipakai pembuat jendela pop-up).
    fn tab_env(&self) -> TabEnv {
        TabEnv {
            window: Rc::downgrade(&self.window),
            settings: self.settings.clone(),
            blocker: self.blocker.clone(),
            proxy: self.proxy.clone(),
            session_key: self.session_key,
            browser_args: self.browser_args.clone(),
            #[cfg(windows)]
            env: self.env.clone(),
            cname: self.cname.clone(),
            dl_skip: self.dl_skip.clone(),
            next_id: self.next_id.clone(),
            popups: self.popups.clone(),
        }
    }

    fn wake(&mut self, i: usize) {
        if self.tabs[i].webview.is_some() {
            return;
        }
        let rect = self.rect_for(i);
        let s = self.settings.borrow().clone();
        let url = if self.tabs[i].url.is_empty() { self.newtab_url() } else { self.tabs[i].url.clone() };
        let visible = self.is_shown(i) && !self.in_tray;
        let tab = &self.tabs[i];
        let cells = TabCells {
            id: tab.id,
            private: tab.private,
            blocked: tab.blocked.clone(),
            page: tab.page.clone(),
            allow_http: tab.allow_http.clone(),
            scripts_on: tab.scripts_on.clone(),
        };
        let zoom = tab.zoom;
        let tenv = self.tab_env();
        match build_tab_view(&tenv, &cells, Some(&url), rect, visible, visible && i == self.active, Some(&mut self.web_context)) {
            Ok(wv) => {
                if self.ext_env && s.extensions_enabled && !self.extensions_loaded && !cells.private {
                    self.extensions_loaded = true;
                    let p = self.proxy.clone();
                    win::load_extensions(&wv, &s.extension_dirs, move |d, r| send(&p, UserEvent::ExtLoaded(d, r)));
                }
                if zoom != 100 {
                    let _ = wv.zoom(zoom as f64 / 100.0);
                }
                self.tabs[i].webview = Some(wv);
                self.tabs[i].suspended = false;
                self.tabs[i].script_gen = self.script_gen;
                self.tabs[i].woke_at = Some(Instant::now());
            }
            Err(e) => log(&format!("gagal membuat tab: {e}")),
        }
    }

    /// Jadikan pop-up yang sudah dibuat (window.open dengan opener) sebagai tab baru di
    /// sebelah tab pembukanya, lalu tampilkan.
    fn adopt_popups(&mut self) {
        let list: Vec<PopupTab> = self.popups.borrow_mut().drain(..).collect();
        for p in list {
            // Pop-up masuk ke jendela pembukanya (WebView-nya mungkin dibuat di jendela lain).
            if let Some(no) = self.win_of_tab(p.opener) {
                self.switch_to(no);
            }
            self.attach_webview(&p.webview);
            let mut t = self.new_tab_struct(&p.url, "", p.cells.private);
            t.id = p.cells.id;
            t.blocked = p.cells.blocked;
            t.page = p.cells.page;
            t.allow_http = p.cells.allow_http;
            t.scripts_on = p.cells.scripts_on;
            t.webview = Some(p.webview);
            t.script_gen = self.script_gen;
            t.popup = true;
            t.opener = p.opener;
            t.popup_at = Some(Instant::now());
            let at = self.tab_index(p.opener).map(|k| k + 1).unwrap_or(self.tabs.len()).min(self.tabs.len());
            self.tabs.insert(at, t);
            if at <= self.active && self.active + 1 < self.tabs.len() {
                self.active += 1;
            }
            log(&format!("pop-up dibuka sebagai tab (opener tetap tersambung): {}", display_url(&p.url)));
            self.activate(at);
        }
    }

    /// Bangun ulang tab yang tampil (bukan halaman internal) di jendela saat ini.
    fn rebuild_shown(&mut self) {
        let shown: Vec<usize> = (0..self.tabs.len()).filter(|&j| self.is_shown(j) && internal_page(&self.tabs[j].url).is_none()).collect();
        for j in shown {
            self.rebuild_tab(j);
        }
    }

    /// Bangun ulang tab `i` (setelan skrip halaman berubah). Tab tersembunyi cukup ditidurkan.
    fn rebuild_tab(&mut self, i: usize) {
        let Some(t) = self.tabs.get_mut(i) else { return };
        let Some(wv) = t.webview.take() else { return };
        if let Ok(u) = wv.url() {
            if !u.is_empty() {
                t.url = u;
            }
        }
        drop(wv);
        t.loading = false;
        if self.is_shown(i) {
            self.wake(i);
        }
    }

    fn open_tab(&mut self, url: &str, activate: bool, private: bool) {
        let private = private || self.settings.borrow().always_private;
        let url = if url.is_empty() { self.newtab_url() } else { url.to_string() };
        let title = if is_newtab(&url) { "Tab baru" } else { "" };
        let tab = self.new_tab_struct(&url, title, private);
        let at = if self.tabs.is_empty() { 0 } else { self.active + 1 };
        self.tabs.insert(at, tab);
        if activate {
            self.activate(at);
            if is_newtab(&url) {
                self.focus_address();
            }
        } else {
            self.wake(at);
            if let Some(wv) = &self.tabs[at].webview {
                let _ = wv.set_visible(false);
            }
        }
        self.save_session();
        self.render();
    }

    fn activate(&mut self, i: usize) {
        if i >= self.tabs.len() {
            return;
        }
        let now = Instant::now();
        // Mengklik tab pasangan split: tukar sisi.
        if self.split == Some(self.tabs[i].id) {
            self.split = self.tabs.get(self.active).map(|t| t.id);
        }
        if let Some(old) = self.tabs.get_mut(self.active) {
            old.last_active = now;
        }
        self.active = i;
        // Setelan skrip halaman berubah sejak tab ini dibangun: bangun ulang.
        if self.tabs[i].webview.is_some() && self.tabs[i].script_gen != self.script_gen {
            self.rebuild_tab(i);
        }
        self.wake(i);
        let partner = self.split.and_then(|id| self.tab_index(id)).filter(|&p| p != i);
        if self.split.is_some() && partner.is_none() {
            self.split = None;
        }
        if let Some(p) = partner {
            if self.tabs[p].webview.is_some() && self.tabs[p].script_gen != self.script_gen {
                self.rebuild_tab(p);
            }
            self.wake(p);
        }
        let suspend = self.settings.borrow().suspend_hidden_tabs;
        let low = self.settings.borrow().low_memory_when_hidden;
        let media_policy = self.settings.borrow().background_media.clone();
        let rects: Vec<Rect> = (0..self.tabs.len()).map(|j| self.rect_for(j)).collect();
        let can_suspend: Vec<bool> = self.tabs.iter().map(|t| self.may_suspend(t)).collect();
        for (j, t) in self.tabs.iter_mut().enumerate() {
            if let Some(wv) = &t.webview {
                let on = j == i || Some(j) == partner;
                if on {
                    t.media_hidden_at = None;
                    t.hidden_at = None;
                    let _ = wv.set_bounds(rects[j]);
                    win::resume(wv);
                    t.suspended = false;
                    set_memory_low(wv, false);
                    let _ = wv.set_visible(!self.in_tray);
                } else {
                    let _ = wv.set_visible(false);
                    if low {
                        set_memory_low(wv, true);
                    }
                    // Media yang sedang diputar mengikuti setelan "Media di tab latar".
                    let playing = playing_audio(wv);
                    if playing && media_policy != "pause" {
                        if media_policy == "timer" && t.media_hidden_at.is_none() {
                            t.media_hidden_at = Some(now);
                        }
                    } else if suspend && can_suspend[j] && !t.loading && t.downloads_live == 0 && t.hidden_at.is_none() {
                        // Ditangguhkan nanti (suspend_hidden_due), bukan saat ini juga: halaman
                        // yang baru ditinggal sering masih bekerja (menyiapkan unduhan untuk
                        // pop-up, mengirim formulir).
                        if playing {
                            pause_media(wv);
                        }
                        t.hidden_at = Some(now);
                    }
                }
            }
        }
        // Proses tab yang kini tampil keluar dari mode efisiensi saat itu juga (tidak menunggu tick).
        let shown_pids: Vec<u32> = [Some(i), partner].into_iter().flatten().map(|j| self.tabs[j].proc_pid).filter(|p| *p != 0 && self.eco_pids.contains(p)).collect();
        if !shown_pids.is_empty() {
            win::set_pids_eco(&shown_pids, false);
            for p in &shown_pids {
                self.eco_pids.remove(p);
            }
        }
        let t = &mut self.tabs[i];
        t.last_active = now;
        t.viewed = true;
        if let Some(wv) = &t.webview {
            let _ = wv.focus();
        }
        self.find_open = false;
        self.save_session();
        self.render();
    }

    fn record_closed_tab(&mut self, t: Tab) {
        if self.split == Some(t.id) {
            self.split = None;
        }
        let heavy = is_heavy_tab(&t);
        if !is_newtab(&t.url) && !t.private {
            self.closed.push(t.url.clone());
            if self.closed.len() > 25 {
                self.closed.remove(0);
            }
        }
        drop(t);
        if heavy {
            self.heavy_tab_gone();
        }
    }

    fn close_other_tabs(&mut self, keep: usize) {
        let kept = self.tabs.remove(keep);
        let removed = std::mem::replace(&mut self.tabs, vec![kept]);
        self.active = 0;
        self.split = None;
        for t in removed {
            self.record_closed_tab(t);
        }
    }

    fn close_tab(&mut self, i: usize) {
        if i >= self.tabs.len() {
            return;
        }
        let t = self.tabs.remove(i);
        self.record_closed_tab(t);
        if self.tabs.is_empty() {
            // Seperti Brave: menutup tab terakhir menutup jendela (ke tray atau keluar).
            // Tab baru disiapkan supaya jendela tidak kosong saat dibuka lagi.
            self.active = 0;
            self.open_tab("", true, false);
            send(&self.proxy, UserEvent::CloseWindow(self.win_no));
            return;
        }
        if i < self.active || self.active >= self.tabs.len() {
            self.active = self.active.saturating_sub(1).min(self.tabs.len() - 1);
        }
        let a = self.active;
        self.activate(a);
    }

    /// Tidurkan tab `i`: WebView dibuang, dimuat ulang saat diklik.
    fn sleep_tab(&mut self, i: usize) {
        if self.is_shown(i) {
            return;
        }
        let Some(t) = self.tabs.get_mut(i) else { return };
        if t.webview.is_none() {
            return;
        }
        let heavy = is_heavy_tab(t);
        if let Some(wv) = &t.webview {
            if let Ok(u) = wv.url() {
                if !u.is_empty() {
                    t.url = u;
                }
            }
        }
        t.webview = None;
        t.loading = false;
        t.suspended = false;
        t.form_dirty = false;
        t.bloat_noted = 0;
        // Perkiraan RAM yang dibebaskan (statistik seperti TabWars).
        let freed = if t.proc_pid != 0 { t.proc_ram / t.proc_shared.max(1) as u64 } else { t.js_heap };
        t.proc_pid = 0;
        t.frame_id = None;
        let why = std::mem::take(&mut self.sleep_why);
        log(&format!(
            "[tidur] tab ditidurkan: {} (±{} MB; alasan: {})",
            if t.url.is_empty() || is_newtab(&t.url) { "(tab baru)".to_string() } else { display_url(&t.url) },
            freed / 1_048_576,
            if why.is_empty() { "lain" } else { why.as_str() }
        ));
        metrics::count("tab_ditidurkan", 1);
        metrics::count("mb_dibebaskan_tidur", freed / 1_048_576);
        self.tab_stats.slept += 1;
        self.tab_stats.ram_freed += freed;
        self.save_tab_stats();
        if heavy {
            self.heavy_tab_gone();
        }
    }

    /// Tab video/berat ditutup atau ditidurkan: prosesnya sudah hilang, tetapi proses GPU masih
    /// memegang buffer dekoder video (100–300 MB) dan proses lain sisa halamannya. Beberapa
    /// detik kemudian (proses tab sempat berhenti) dirapikan, termasuk GPU.
    fn heavy_tab_gone(&mut self) {
        self.gpu_trim = true;
        self.trim_force = true;
        let due = Instant::now() + Duration::from_secs(4);
        if self.next_trim.is_none_or(|t| t > due) {
            self.next_trim = Some(due);
        }
    }

    fn save_sessions(&self) {
        if let Ok(t) = serde_json::to_string(&self.sessions) {
            let _ = store::write_atomic(&data_dir().join("sessions.json"), t.as_bytes(), true);
        }
    }

    fn save_tab_stats(&self) {
        if let Ok(t) = serde_json::to_string(&self.tab_stats) {
            let _ = store::write_atomic(&data_dir().join("tab-stats.json"), t.as_bytes(), false);
        }
    }

    fn active_webview(&self) -> Option<&WebView> {
        self.tabs.get(self.active).and_then(|t| t.webview.as_ref())
    }

    fn navigate_active(&mut self, url: &str, typed: bool) {
        if self.tabs.is_empty() {
            self.open_tab(url, true, false);
            return;
        }
        let i = self.active;
        self.tabs[i].url = url.to_string();
        *self.tabs[i].allow_http.borrow_mut() = if typed && url.starts_with("http://") { Some(url.to_string()) } else { None };
        if let Some(wv) = &self.tabs[i].webview {
            let _ = wv.load_url(url);
            let _ = wv.focus();
        } else {
            self.wake(i);
        }
        self.render();
    }

    fn open_internal(&mut self, name: &str) {
        let url = internal_url(name);
        // Halaman internal yang sudah terbuka dipakai lagi.
        if let Some(i) = self.tabs.iter().position(|t| t.url == url) {
            self.activate(i);
            return;
        }
        if self.tabs.get(self.active).is_some_and(|t| is_newtab(&t.url)) {
            self.navigate_active(&url, false);
        } else {
            self.open_tab(&url, true, false);
        }
    }

    fn focus_address(&self) {
        let _ = self.toolbar.focus();
        let _ = self.toolbar.evaluate_script("window.ovner && ovner.focusAddress()");
    }

    // ---- hemat RAM --------------------------------------------------------

    /// Masuk mode hemat (ke tray atau diminimalkan).
    fn enter_background(&mut self) {
        if self.background {
            return;
        }
        self.background = true;
        self.bg_since = Some(Instant::now());
        self.bg_suspended = false;
        let s = self.settings.borrow().clone();
        for t in &mut self.tabs {
            if let Some(wv) = &t.webview {
                if s.low_memory_when_hidden {
                    set_memory_low(wv, true);
                }
                if s.suspend_hidden_tabs && self.in_tray {
                    let _ = wv.set_visible(false);
                    // Musik tetap berputar di tray bila setelan media tidak "langsung berhenti".
                    if playing_audio(wv) && s.background_media != "pause" {
                        if s.background_media == "timer" && t.media_hidden_at.is_none() {
                            t.media_hidden_at = Some(Instant::now());
                        }
                        continue;
                    }
                    if t.downloads_live > 0 {
                        continue;
                    }
                    win::try_suspend(wv);
                    t.suspended = true;
                }
            }
        }
        self.refresh_eco();
        if s.trim_when_hidden {
            // Beri waktu WebView2 membuang cache dulu, baru working set dikosongkan.
            self.next_trim = Some(Instant::now() + Duration::from_secs(3));
            self.trim_force = true;
        }
        log(&format!("mode hemat: {}", if self.in_tray { "tray" } else { "diminimalkan" }));
    }

    /// Jendela yang diminimalkan lebih dari 30 detik: tabnya disembunyikan dan ditangguhkan
    /// (seperti di tray), kecuali yang memutar media atau mengunduh. Dibangunkan lagi saat jendela
    /// dibuka (leave_background → activate).
    fn suspend_minimized(&mut self) {
        if !self.background || self.in_tray || self.bg_suspended || self.bg_since.is_none_or(|t| t.elapsed() < Duration::from_secs(30)) {
            return;
        }
        self.bg_suspended = true;
        let s = self.settings.borrow().clone();
        if !s.suspend_hidden_tabs {
            return;
        }
        let mut n = 0;
        let can_suspend: Vec<bool> = self.tabs.iter().map(|t| self.may_suspend(t) && !self.opener_busy(t.id)).collect();
        for (k, t) in self.tabs.iter_mut().enumerate() {
            let Some(wv) = &t.webview else { continue };
            if t.suspended || t.downloads_live > 0 || t.loading || !can_suspend[k] {
                continue;
            }
            if playing_audio(wv) && s.background_media != "pause" {
                continue;
            }
            let _ = wv.set_visible(false);
            win::try_suspend(wv);
            t.suspended = true;
            n += 1;
        }
        if n > 0 {
            log(&format!("jendela {} diminimalkan: {n} tab ditangguhkan", self.win_no));
        }
    }

    /// Mode efisiensi per jendela: proses halaman yang semua tabnya tersembunyi (jendela
    /// diminimalkan, atau tab latar) diberi EcoQoS dan prioritas rendah; proses yang menampilkan
    /// tab di jendela terlihat, memutar media, memuat, atau mengunduh tetap normal.
    fn update_renderer_eco(&mut self) {
        let on = self.settings.borrow().efficiency_mode && !self.eco_on && !self.downloading() && self.frames_ok;
        if !on {
            if !self.eco_pids.is_empty() && !self.eco_on {
                let pids: Vec<u32> = self.eco_pids.drain().collect();
                win::set_pids_eco(&pids, false);
            }
            self.eco_pids.clear();
            return;
        }
        // Pemetaan proses → tab diperlukan; diminta paling sering tiap 10 detik.
        self.request_renderer_frames(true);
        let mut awake: HashSet<u32> = self.ui_pids.iter().copied().collect();
        let mut idle: HashSet<u32> = HashSet::new();
        let mut look = |tabs: &[Tab], active: usize, split: Option<u64>, background: bool| {
            for (j, t) in tabs.iter().enumerate() {
                let Some(wv) = &t.webview else { continue };
                if t.proc_pid == 0 {
                    continue;
                }
                let shown = (j == active || split == Some(t.id)) && !background;
                if shown || t.loading || t.downloads_live > 0 || t.media_hidden_at.is_some() || playing_audio(wv) {
                    awake.insert(t.proc_pid);
                } else {
                    idle.insert(t.proc_pid);
                }
            }
        };
        look(&self.tabs, self.active, self.split, self.background || self.in_tray);
        for w in &self.others {
            look(&w.tabs, w.active, w.split, w.background || self.in_tray);
        }
        let idle_now: HashSet<u32> = idle.difference(&awake).copied().collect();
        // Histeresis: proses baru dihematkan bila menganggur di dua pemeriksaan berturut-turut
        // (dulu bolak-balik hemat/tidak tiap 10 detik → log penuh dan CPU terbuang).
        let want: HashSet<u32> = idle_now.iter().filter(|p| self.eco_prev_idle.contains(p) || self.eco_pids.contains(p)).copied().collect();
        self.eco_prev_idle = idle_now;
        let start: Vec<u32> = want.difference(&self.eco_pids).copied().collect();
        let stop: Vec<u32> = self.eco_pids.difference(&want).copied().collect();
        if !start.is_empty() {
            win::set_pids_eco(&start, true);
        }
        if !stop.is_empty() {
            win::set_pids_eco(&stop, false);
        }
        // Dicatat hanya bila jumlahnya berubah (dulu tiap 10 detik, memenuhi log).
        // Paling sering tiap 10 menit.
        if (!start.is_empty() || !stop.is_empty()) && self.eco_logged.is_none_or(|t| t.elapsed() >= Duration::from_secs(600)) {
            self.eco_logged = Some(Instant::now());
            log(&format!("[ram] efisiensi per proses: {} proses hemat (+{} -{})", want.len(), start.len(), stop.len()));
        }
        self.eco_pids = want;
    }

    fn leave_background(&mut self) {
        if !self.background {
            return;
        }
        self.background = false;
        self.bg_since = None;
        self.bg_suspended = false;
        self.next_trim = None;
        self.refresh_eco();
        // activate() membangunkan tab aktif (dan pasangan split) dan menampilkannya lagi.
        let a = self.active;
        self.activate(a);
    }

    fn hide_to_tray(&mut self) {
        self.in_tray = true;
        self.each_window(|a| {
            a.window.set_visible(false);
            a.enter_background();
        });
        self.push_usage();
    }

    fn show_from_tray(&mut self) {
        self.in_tray = false;
        let focus = self.focused_win;
        self.each_window(|a| {
            a.window.set_visible(true);
            a.window.set_minimized(false);
            a.leave_background();
            let x = a.active;
            a.activate(x);
        });
        self.switch_to(focus);
        self.window.set_focus();
    }

    /// Unduhan selesai/dibatalkan: kembalikan RAM yang terpakai selama mengunduh (buffer jaringan
    /// dan disk) bila tidak ada unduhan lain yang masih berjalan.
    fn trim_after_download(&mut self) {
        let busy = self.downloads.iter().filter(|d| d.state == "progress" || d.state == "paused").count();
        if busy <= 1 {
            self.next_trim = Some(Instant::now() + Duration::from_secs(3));
            self.trim_force = true;
        }
    }

    /// Rapikan RAM sekarang atas permintaan (menu, tidurkan semua): tetap cerdas, tetapi
    /// tanpa menunggu jarak/syarat bertambah.
    fn trim_now(&mut self) -> u32 {
        self.trim_smart(true)
    }

    /// Rapikan RAM cerdas: hanya proses yang tidak sedang dipakai (lihat memtrim.rs).
    fn trim_smart(&mut self, force: bool) -> u32 {
        let now = Instant::now();
        let procs = usage::snapshot();
        let all_bg = self.all_background();
        let idle = win::idle_secs();
        let user_idle = idle >= 30;
        // Tab video/berat baru ditutup/ditidurkan: GPU dan proses tanpa tab boleh dirapikan.
        let gone = std::mem::take(&mut self.gpu_trim);
        let net_busy = self.downloading() || !self.pdf_race.is_empty() || !self.video_jobs.is_empty();
        // RAM Windows menipis (tersedia < 25%): boleh merapikan lebih agresif.
        let pressure = win::mem_status().is_some_and(|(total, avail)| avail < total / 4);
        let calm = all_bg || pressure;
        // Peta proses → tab dianggap segar bila diminta dalam 30 detik terakhir.
        let map_fresh = self.frames_ok && !self.renderer_frames.is_empty() && self.frames_at.elapsed() < Duration::from_secs(30);
        let (mut shown, mut busy, mut known) = (HashSet::new(), HashSet::new(), HashSet::new());
        let (mut audio, mut loading) = (false, false);
        let mut look = |tabs: &[Tab], active: usize, split: Option<u64>, background: bool| {
            for (j, t) in tabs.iter().enumerate() {
                let Some(wv) = &t.webview else { continue };
                let playing = playing_audio(wv);
                audio |= playing;
                loading |= t.loading;
                if t.proc_pid == 0 {
                    continue;
                }
                known.insert(t.proc_pid);
                if (j == active || split == Some(t.id)) && !background {
                    shown.insert(t.proc_pid);
                }
                if playing || t.loading || t.downloads_live > 0 {
                    busy.insert(t.proc_pid);
                }
            }
        };
        look(&self.tabs, self.active, self.split, self.background || self.in_tray);
        for w in &self.others {
            look(&w.tabs, w.active, w.split, w.background || self.in_tray);
        }
        let fresh_cpu: HashMap<u32, f64> = if self.stats_at.elapsed() < Duration::from_secs(5) { self.stats.iter().map(|p| (p.pid, p.cpu)).collect() } else { HashMap::new() };
        let cands: Vec<memtrim::Candidate> = procs
            .iter()
            .filter(|p| p.kind != "crashpad")
            .map(|p| {
                let pid = p.pid;
                let blocked = match p.kind.as_str() {
                    "renderer" if self.ui_pids.contains(&pid) => (!all_bg).then_some("toolbar dipakai"),
                    "renderer" if !map_fresh => (!all_bg).then_some("peta tab belum ada"),
                    "renderer" if shown.contains(&pid) => Some("tab terlihat"),
                    "renderer" if busy.contains(&pid) => Some("tab memutar suara/memuat/mengunduh"),
                    "renderer" if !known.contains(&pid) => (!(all_bg || user_idle || gone)).then_some("sedang dipakai"),
                    "renderer" => None,
                    "gpu" if audio => Some("video/suara diputar"),
                    "gpu" if !(all_bg || gone || user_idle) => Some("jendela terbuka (GPU menggambar)"),
                    "gpu" => None,
                    "network" if net_busy || loading => Some("jaringan dipakai"),
                    // Proses inti & jaringan dipakai terus selama jendela terbuka: merapikannya
                    // hanya membuat halamannya dibaca ulang dari disk (memantul).
                    "network" | "browser" => (!(calm || idle >= 120 || gone)).then_some("dipakai jendela yang terbuka"),
                    "audio" => audio.then_some("suara diputar"),
                    // Proses Ovner sendiri: jendela/toolbar digambar WebView2, prosesnya hampir
                    // selalu menganggur; sisa saat mulai (mesin filter iklan) tidak perlu ditahan.
                    "ovner" => None,
                    _ => (!(calm || idle >= 120 || gone)).then_some("sedang dipakai"),
                };
                let blocked = blocked.or_else(|| fresh_cpu.get(&pid).filter(|c| **c > 5.0).map(|_| "CPU sibuk"));
                memtrim::Candidate { pid, kind: p.kind.clone(), working: p.working, blocked }
            })
            .collect();
        let every = self.settings.borrow().trim_every_minutes.max(1) as u64;
        let (pick, skipped) = self.trimmer.choose(now, &cands, Duration::from_secs(every * 60), force, pressure);
        let kind_of: HashMap<u32, String> = procs.iter().map(|p| (p.pid, p.kind.clone())).collect();
        let done: Vec<memtrim::Trimmed> = win::trim_pids(&pick)
            .into_iter()
            .map(|(pid, before, after)| memtrim::Trimmed { pid, kind: kind_of.get(&pid).cloned().unwrap_or_default(), before, after })
            .collect();
        let n = done.len() as u32;
        let (before, after) = done.iter().fold((0u64, 0u64), |(b, a), t| (b + t.before, a + t.after));
        let mut why: Vec<String> = skipped.iter().map(|(k, w)| format!("{k}: {w}")).collect();
        why.dedup();
        metrics::count("proses_dirapikan", n as u64);
        metrics::count("mb_dirapikan", before.saturating_sub(after) / 1_048_576);
        if n > 0 || force {
            log(&format!(
                "[ram] RAM dirapikan ({n} proses{}): {} MB dilepas dari RAM aktif (hasil sebenarnya diukur 1 menit kemudian){}",
                if force { ", diminta" } else { "" },
                before.saturating_sub(after) / 1_048_576,
                if why.is_empty() { String::new() } else { format!("; dilewati: {}", why.join(", ")) }
            ));
        }
        let alive: Vec<u32> = procs.iter().map(|p| p.pid).collect();
        self.trimmer.retain(&alive);
        self.trimmer.record(now, done);
        n
    }

    /// 60 detik setelah dirapikan: apakah hasilnya bertahan?
    fn check_trim_result(&mut self) {
        if !self.trimmer.check_due(Instant::now()) {
            return;
        }
        let cur: HashMap<u32, u64> = usage::snapshot().into_iter().map(|p| (p.pid, p.working)).collect();
        if let Some(v) = self.trimmer.evaluate(&cur) {
            let mb = |b: u64| b / 1_048_576;
            let bounced: Vec<String> = v.bounced.iter().map(|(k, x)| format!("{k} (jeda ×{x})")).collect();
            log(&format!(
                "[ram] INFO: hasil rapikan 1 menit kemudian: {} MB sebelum → {} MB sekarang ({}% tetap lepas){}",
                mb(v.before),
                mb(v.now),
                v.held_pct(),
                if bounced.is_empty() { String::new() } else { format!("; memantul (dirapikan lebih jarang, berhenti setelah 2×): {}", bounced.join(", ")) }
            ));
        }
    }

    /// RAM Windows hampir habis: tidurkan tab di belakang yang paling lama tidak dipakai,
    /// satu tiap 5 detik, sampai tersedia lagi 1,5× batas.
    fn check_low_memory(&mut self) {
        if !self.settings.borrow().low_mem_sleep {
            return;
        }
        let Some((total, avail)) = win::mem_status() else { return };
        let th = memtrim::low_memory_threshold(total);
        if avail >= th {
            if self.mem_low && avail > th / 2 * 3 {
                self.mem_low = false;
                log(&format!("RAM Windows kembali aman: tersedia {} MB", avail / 1_048_576));
            }
            if !self.mem_low {
                return;
            }
        } else if !self.mem_low {
            self.mem_low = true;
            log(&format!("RAM Windows hampir habis: tersedia {} dari {} MB", avail / 1_048_576, total / 1_048_576));
        }
        if self.mem_low_at.elapsed() < Duration::from_secs(5) {
            return;
        }
        self.mem_low_at = Instant::now();
        let mut oldest: Option<(u32, u64, Instant)> = None;
        self.each_window(|a| {
            for j in 0..a.tabs.len() {
                let t = &a.tabs[j];
                if t.webview.is_none() || a.sleep_guard(j).is_some() {
                    continue;
                }
                if oldest.is_none_or(|(_, _, at)| t.last_active < at) {
                    oldest = Some((a.win_no, t.id, t.last_active));
                }
            }
        });
        let Some((no, id, _)) = oldest else { return };
        let cur = self.win_no;
        if self.switch_to(no) {
            if let Some(j) = self.tab_index(id) {
                log(&format!("RAM Windows sesak: tab {} ditidurkan", display_url(&self.tabs[j].url)));
                self.sleep_why = "RAM Windows hampir habis".into();
                self.sleep_tab(j);
                self.render();
            }
            self.switch_to(cur);
        }
    }

    /// Penjaga tab membengkak (tiap 60 detik): minta peta proses → tab; hasilnya diperiksa di
    /// `check_bloat` saat peta itu tiba.
    fn bloat_tick(&mut self) {
        // Di tray/diminimalkan tab di belakang sudah dibekukan atau tidur: tidak perlu diukur.
        let on = {
            let s = self.settings.borrow();
            s.bloat_guard || s.ai_reload_bloated
        };
        if !on || self.bloat_at.elapsed() < Duration::from_secs(60) || self.all_background() {
            return;
        }
        self.bloat_at = Instant::now();
        if self.stats_at.elapsed() > Duration::from_secs(5) {
            self.stats = usage::snapshot();
        }
        self.bloat_pending = true;
        self.request_renderer_frames(true);
    }

    fn check_bloat(&mut self) {
        let (guard, limit) = {
            let s = self.settings.borrow();
            (s.bloat_guard, s.bloat_mb as u64 * 1_048_576)
        };
        self.reload_bloated_ai();
        if !guard {
            return;
        }
        let mut note: Option<(u64, u64)> = None;
        self.each_window(|a| {
            let mut changed = false;
            for j in 0..a.tabs.len() {
                let t = &a.tabs[j];
                // Proses yang dipakai beberapa tab tidak bisa dibebankan ke satu tab.
                if t.webview.is_none() || t.proc_pid == 0 || t.proc_shared > 1 || t.proc_ram < limit {
                    continue;
                }
                let mb = t.proc_ram / 1_048_576;
                if a.is_shown(j) {
                    // Tab yang sedang dilihat tidak dimuat ulang sendiri: cukup diberi tahu (lagi
                    // bila tumbuh 50% sejak pemberitahuan terakhir). Selagi memutar video/suara
                    // tidak diganggu: buffer video memang besar dan kualitasnya tidak diturunkan.
                    if t.webview.as_ref().is_some_and(playing_audio) {
                        continue;
                    }
                    if !a.background && (t.bloat_noted == 0 || mb >= t.bloat_noted * 3 / 2) {
                        a.tabs[j].bloat_noted = mb;
                        note = Some((a.tabs[j].id, mb));
                    }
                    continue;
                }
                if a.sleep_guard(j).is_some() {
                    continue;
                }
                log(&format!("penjaga tab: {} memakai {mb} MB (batas {} MB), ditidurkan", display_url(&t.url), limit / 1_048_576));
                a.sleep_why = format!("membengkak {mb} MB");
                a.sleep_tab(j);
                changed = true;
            }
            if changed {
                a.render();
            }
        });
        if let Some((id, mb)) = note {
            log(&format!("penjaga tab: tab yang dilihat memakai {mb} MB, pemberitahuan ditampilkan"));
            self.mem_note = Some((id, mb));
            self.last_render_key.clear();
            self.render();
        }
    }

    /// Situs AI: tab di belakang yang membengkak (riwayat percakapan panjang menumpuk di memori
    /// JavaScript) dimuat ulang supaya kembali kecil, tetap hidup (tidak ditidurkan). Hanya bila
    /// tab sudah ≥ 10 menit tidak dilihat, prosesnya tidak dipakai tab lain, tidak sedang
    /// mengetik/menjawab, dan paling sering sekali per 30 menit per tab.
    fn reload_bloated_ai(&mut self) {
        let (on, limit, sites, guard_limit) = {
            let s = self.settings.borrow();
            // Tab di atas batas penjaga tab membengkak ditidurkan penjaga itu, bukan dimuat ulang.
            (s.ai_reload_bloated, s.ai_reload_mb as u64 * 1_048_576, s.ai_sites.clone(), if s.bloat_guard { s.bloat_mb as u64 * 1_048_576 } else { u64::MAX })
        };
        if !on {
            return;
        }
        // Halaman sendiri yang memutuskan: bila ada teks yang sedang diketik atau jawaban yang
        // sedang ditulis (tombol berhenti), tidak dimuat ulang.
        const JS: &str = r#"(function(){try{
if(document.querySelector('[data-testid="stop-button"],button[aria-label*="stop" i],button[aria-label*="hentikan" i]'))return "sibuk";
var e=document.querySelectorAll('textarea,[contenteditable="true"]');
for(var i=0;i<e.length;i++){var v=e[i].tagName==='TEXTAREA'?e[i].value:e[i].textContent;if(v&&v.trim())return "mengetik";}
setTimeout(function(){location.reload();},0);return "dimuat";
}catch(x){return "galat";}})()"#;
        self.each_window(|a| {
            for j in 0..a.tabs.len() {
                let t = &a.tabs[j];
                if t.webview.is_none() || t.suspended || t.loading || t.form_dirty || t.proc_pid == 0 || t.proc_shared > 1 || t.proc_ram < limit || t.proc_ram >= guard_limit {
                    continue;
                }
                if a.is_shown(j) || t.last_active.elapsed() < Duration::from_secs(600) || t.ai_reload_at.is_some_and(|x| x.elapsed() < Duration::from_secs(1800)) {
                    continue;
                }
                let Some(host) = host_of(&t.url).filter(|h| settings::host_in(&sites, h)) else { continue };
                if a.sleep_guard(j).is_some() {
                    continue;
                }
                let mb = t.proc_ram / 1_048_576;
                a.tabs[j].ai_reload_at = Some(Instant::now());
                if let Some(wv) = &a.tabs[j].webview {
                    let _ = wv.evaluate_script_with_callback(JS, move |r| {
                        if r.contains("dimuat") {
                            log(&format!("[ai] tab AI membengkak {mb} MB di {host}, dimuat ulang"));
                        } else {
                            log(&format!("[ai] tab AI membengkak {mb} MB di {host}, tidak dimuat ulang ({})", r.trim_matches('"')));
                        }
                    });
                }
            }
        });
    }

    /// Alasan tab `j` tidak boleh ditidurkan (None = boleh). Dipakai tidur otomatis, menu
    /// "Tidurkan semua tab lain", pindah ke daftar, penjaga tab membengkak, dan RAM sesak.
    fn sleep_guard(&self, j: usize) -> Option<&'static str> {
        let t = self.tabs.get(j)?;
        // Halaman yang terakhir dilihat di jendela ini tidak ditidurkan (saat diminimalkan/di tray
        // cukup dibekukan), supaya muncul lagi tanpa dimuat ulang.
        if self.is_shown(j) {
            return Some("terlihat");
        }
        let wv = t.webview.as_ref()?;
        if t.downloads_live > 0 {
            return Some("mengunduh");
        }
        if self.opener_busy(t.id) {
            return Some("pop-up baru dibuka");
        }
        if playing_audio(wv) && self.settings.borrow().background_media != "pause" {
            return Some("memutar suara");
        }
        let s = self.settings.borrow();
        if s.sleep_skip_forms && t.form_dirty {
            return Some("formulir sedang diisi");
        }
        let host = host_of(&t.url).map(|h| settings::norm_host(&h)).unwrap_or_default();
        if !host.is_empty() && host_in(&s.sleep_never_sites, &host) {
            return Some("situs tidak pernah ditidurkan");
        }
        None
    }

    /// "Pindahkan ke daftar" (seperti OneTab): tab jendela ini ditutup dan disimpan sebagai satu
    /// kelompok di halaman Daftar & sesi tab. `all` = termasuk tab yang sedang dilihat.
    /// Tab privat, halaman internal, dan tab yang dilindungi (memutar suara, mengunduh,
    /// formulir sedang diisi) tetap terbuka.
    fn move_to_list(&mut self, all: bool) {
        let mut ids = Vec::new();
        let mut tabs = Vec::new();
        let mut kept = 0;
        for j in 0..self.tabs.len() {
            let t = &self.tabs[j];
            if t.private || is_newtab(&t.url) || internal_page(&t.url).is_some() {
                continue;
            }
            let shown = self.is_shown(j);
            if shown && !all {
                continue;
            }
            // Untuk tab yang sedang dilihat (pilihan "semua"), hanya unduhan/suara/formulir yang
            // menahannya; untuk tab lain, pengaman tidur yang sama.
            let guard = if shown { t.downloads_live > 0 || t.form_dirty || t.webview.as_ref().is_some_and(playing_audio) } else { self.sleep_guard(j).is_some_and(|g| g != "situs tidak pernah ditidurkan") };
            if guard {
                kept += 1;
                continue;
            }
            let url = t.webview.as_ref().and_then(|w| w.url().ok()).filter(|u| !u.is_empty()).unwrap_or_else(|| t.url.clone());
            tabs.push(SessionTab { url, title: t.title.clone() });
            ids.push(t.id);
        }
        if tabs.is_empty() {
            log(&format!("pindahkan ke daftar: tidak ada tab yang bisa dipindah ({kept} dilindungi)"));
            if all {
                self.open_internal("sessions");
            }
            return;
        }
        let saved = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let name = format!("{} {}", t(self.lang, "p.tablist"), self.sessions.iter().filter(|x| x.list).count() + 1);
        log(&format!("pindahkan ke daftar: {} tab ditutup dan disimpan, {kept} dilindungi", tabs.len()));
        self.sessions.insert(0, SavedSession { name, saved, tabs, list: true });
        self.tab_stats.sessions_saved += 1;
        self.save_sessions();
        self.save_tab_stats();
        // Halaman daftar dibuka dulu (supaya jendela tidak pernah kosong), lalu tab ditutup.
        let list_url = internal_url("sessions");
        if let Some(k) = self.tabs.iter().position(|t| t.url == list_url) {
            if all {
                self.activate(k);
            }
        } else {
            self.open_tab(&list_url, all, false);
        }
        let active_id = self.tabs.get(self.active).map(|t| t.id);
        self.tabs.retain(|t| !ids.contains(&t.id));
        if self.split.is_some_and(|id| ids.contains(&id)) {
            self.split = None;
        }
        self.active = active_id.and_then(|id| self.tab_index(id)).or_else(|| self.tabs.iter().position(|t| t.url == list_url)).unwrap_or(0).min(self.tabs.len().saturating_sub(1));
        let a = self.active;
        self.activate(a);
        self.save_session();
        if let Some(k) = self.tabs.iter().position(|t| t.url == list_url) {
            self.push_page_state(k);
        }
    }

    /// Halaman meminta tab pop-up ditutup (window.close, sering langsung setelah memicu unduhan:
    /// Gemini). Menutup WebView pop-up membuat unduhan WebView2-nya berhenti di 0 byte, jadi
    /// pop-up yang sedang/baru akan mengunduh hanya disembunyikan dan ditutup setelah unduhannya
    /// selesai (atau `POPUP_CLOSE_GRACE` bila ternyata tidak ada unduhan).
    fn script_close(&mut self, id: u64) {
        let Some(i) = self.tab_index(id).filter(|&i| self.tabs[i].popup) else { return };
        let live = self.tabs[i].downloads_live;
        let young = self.tabs[i].popup_at.is_some_and(|t| t.elapsed() < POPUP_CLOSE_GRACE);
        if live == 0 && !young {
            self.close_tab(i);
            return;
        }
        log(&format!("[tab] pop-up minta ditutup halaman; ditunda sampai unduhannya selesai ({live} berjalan)"));
        let t = &mut self.tabs[i];
        t.close_after_dl = true;
        if t.close_requested.is_none() {
            t.close_requested = Some(Instant::now());
        }
        if self.active == i {
            let opener = self.tabs[i].opener;
            let back = self.tab_index(opener).or_else(|| (0..self.tabs.len()).filter(|&j| j != i).max_by_key(|&j| self.tabs[j].last_active));
            if let Some(j) = back {
                self.activate(j);
            }
        }
    }

    /// Pop-up yang ditunda penutupannya: tutup setelah tidak ada unduhan lagi.
    fn close_deferred_popups(&mut self) {
        let due: Vec<u64> = self
            .tabs
            .iter()
            .filter(|t| t.close_requested.is_some_and(|c| c.elapsed() >= POPUP_CLOSE_GRACE) && t.downloads_live == 0)
            .filter(|t| !self.downloads.iter().any(|d| d.tab == t.id && d.state == "progress"))
            .map(|t| t.id)
            .collect();
        for id in due {
            if let Some(i) = self.tab_index(id) {
                if self.tabs.len() > 1 {
                    self.close_tab(i);
                }
            }
        }
    }

    /// Tab `id` baru saja membuka pop-up (kurang dari `OPENER_GUARD`): halaman pembuka mungkin
    /// masih menyiapkan berkas atau isi untuk pop-up itu, jadi jangan dibekukan/ditidurkan.
    fn opener_busy(&self, id: u64) -> bool {
        self.tabs.iter().any(|t| t.opener == id && t.popup_at.is_some_and(|at| at.elapsed() < OPENER_GUARD))
    }

    /// Tab yang sudah tersembunyi lebih dari `SUSPEND_DELAY` ditangguhkan (setelan
    /// "Tangguhkan tab di belakang"). Dulu langsung saat ditinggal, sehingga halaman yang sedang
    /// menyiapkan unduhan untuk pop-up berhenti di tengah jalan.
    fn suspend_hidden_due(&mut self) {
        if !self.settings.borrow().suspend_hidden_tabs {
            return;
        }
        let due: Vec<usize> = (0..self.tabs.len())
            .filter(|&j| {
                let t = &self.tabs[j];
                t.webview.is_some()
                    && !t.suspended
                    && t.hidden_at.is_some_and(|h| h.elapsed() >= SUSPEND_DELAY)
                    && !self.is_shown(j)
                    && !t.loading
                    && t.downloads_live == 0
                    && self.may_suspend(t)
                    && !self.opener_busy(t.id)
            })
            .collect();
        let policy = self.settings.borrow().background_media.clone();
        for j in due {
            let t = &mut self.tabs[j];
            let Some(wv) = &t.webview else { continue };
            if playing_audio(wv) && policy != "pause" {
                continue;
            }
            win::try_suspend(wv);
            t.suspended = true;
            t.hidden_at = None;
        }
    }

    /// Pop-up yang tetap kosong (tidak menjadi halaman maupun unduhan) dicatat sekali, supaya
    /// unduhan yang "tidak terjadi apa-apa" terlihat di log.
    fn watch_popups(&mut self) {
        for t in self.tabs.iter_mut() {
            if !t.popup || t.popup_warned || t.downloads_live > 0 || t.close_after_dl {
                continue;
            }
            let Some(at) = t.popup_at else { continue };
            if at.elapsed() < POPUP_BLANK_WARN {
                continue;
            }
            // Hanya pop-up yang baru dibuat: tab pop-up lama yang dibangunkan dari tidur sempat
            // bernilai about:blank sebentar (peringatan palsu 0.8.32).
            if at.elapsed() >= OPENER_GUARD || t.webview.is_none() {
                t.popup_warned = true;
                continue;
            }
            let url = t.webview.as_ref().and_then(|w| w.url().ok()).unwrap_or_else(|| t.url.clone());
            if is_newtab(&url) {
                t.popup_warned = true;
                log(&format!(
                    "[tab] PERINGATAN: pop-up masih kosong setelah {} detik (pembuka tab #{}); bila ini tombol unduh, unduhannya tidak dimulai oleh halaman",
                    POPUP_BLANK_WARN.as_secs(),
                    t.opener
                ));
            }
        }
    }

    /// Tab di belakang boleh ditangguhkan (dibekukan)? Situs "tidak pernah ditidurkan" juga
    /// tidak dibekukan, supaya notifikasi dan sesi loginnya tetap jalan.
    fn may_suspend(&self, t: &Tab) -> bool {
        let s = self.settings.borrow();
        let host = host_of(&t.url).map(|h| settings::norm_host(&h)).unwrap_or_default();
        host.is_empty() || !host_in(&s.sleep_never_sites, &host)
    }

    /// Tab mana yang perlu ditidurkan sekarang. Aturan (tab tidur bila salah satu terpenuhi):
    /// - tidak dibuka lebih lama dari `sleep_tabs_minutes` (atau `sleep_minimized_secs` bila
    ///   jendela diminimalkan/di tray dan setelan itu menyala; yang lebih cepat yang dipakai);
    /// - berada di luar `keep_live_tabs` tab yang terakhir dipakai (tab terlindung tidak memakai
    ///   jatah; tab yang belum pernah dilihat hanya ikut aturan waktu).
    fn sleep_plan(&self) -> Vec<(usize, String)> {
        let (mins, keep, fast, fast_secs) = {
            let s = self.settings.borrow();
            (s.sleep_tabs_minutes, s.keep_live_tabs as usize, s.sleep_minimized, s.sleep_minimized_secs as u64)
        };
        let mut limit = (mins > 0).then(|| Duration::from_secs(mins * 60));
        if self.background && fast {
            let f = Duration::from_secs(fast_secs);
            limit = Some(limit.map_or(f, |l| l.min(f)));
        }
        let mut free: Vec<usize> = (0..self.tabs.len()).filter(|&j| self.sleep_guard(j).is_none()).collect();
        let fast_on = self.background && fast && limit.is_some_and(|l| l.as_secs() == fast_secs);
        let why_time = if fast_on { format!("diminimalkan/di tray > {fast_secs} detik") } else { format!("tidak dibuka > {mins} menit") };
        let mut out: Vec<(usize, String)> = free.iter().copied().filter(|&j| limit.is_some_and(|l| self.tabs[j].last_active.elapsed() >= l)).map(|j| (j, why_time.clone())).collect();
        if keep > 0 {
            // Urutkan dari yang paling baru dipakai; tab yang baru saja ditinggal (<3 detik)
            // dibiarkan dulu supaya bolak-balik cepat tidak memuat ulang halaman.
            free.retain(|&j| self.tabs[j].viewed && !self.tabs[j].loading);
            free.sort_by_key(|&j| std::cmp::Reverse(self.tabs[j].last_active));
            for &j in free.iter().skip(keep) {
                if self.tabs[j].last_active.elapsed() >= Duration::from_secs(3) && !out.iter().any(|(k, _)| *k == j) {
                    out.push((j, format!("di luar {keep} tab terakhir")));
                }
            }
        }
        out.sort_unstable_by_key(|(j, _)| *j);
        out
    }

    /// Tidurkan tab yang lama tidak dibuka atau di luar "N tab terakhir".
    fn sleep_idle_tabs(&mut self) {
        let plan = self.sleep_plan();
        for (j, why) in &plan {
            self.sleep_why = why.clone();
            self.sleep_tab(*j);
        }
        if !plan.is_empty() {
            self.render();
        }
    }

    // ---- tampilan ---------------------------------------------------------

    fn render(&mut self) {
        if !self.toolbar_ready {
            return;
        }
        let s = self.settings.borrow();
        let tabs: Vec<Value> = self
            .tabs
            .iter()
            .enumerate()
            .map(|(j, t)| {
                json!({
                    "id": t.id,
                    "title": if t.title.is_empty() { display_url(&t.url) } else { t.title.clone() },
                    "url": t.url,
                    "active": j == self.active,
                    "sleeping": t.webview.is_none() && j != self.active,
                    "loading": t.loading,
                    "private": t.private,
                    "split": self.split == Some(t.id),
                })
            })
            .collect();
        let tab = self.tabs.get(self.active);
        let url = tab.map(|t| display_url(&t.url)).unwrap_or_default();
        let host = tab.and_then(|t| host_of(&t.url));
        let shield_on = s.block_ads && !host.as_deref().is_some_and(|h| s.is_exception(h));
        let site = host.as_deref().filter(|_| tab.is_some_and(|t| internal_page(&t.url).is_none())).unwrap_or("");
        let (can_back, can_forward) = tab.and_then(|t| t.webview.as_ref()).map(nav_state).unwrap_or((false, false));
        let bookmarks: Vec<Value> = self.store.bookmarks.iter().map(|b| json!({"title": b.title, "url": b.url, "folder": b.folder})).collect();
        let dark = {
            let h = settings::norm_host(site);
            let site_state = if host_in(&s.dark_on_sites, &h) {
                "on"
            } else if host_in(&s.dark_off_sites, &h) {
                "off"
            } else {
                "default"
            };
            json!({
                "mode": s.dark_mode, "engine": s.dark_engine,
                "b": s.dark_brightness, "c": s.dark_contrast, "se": s.dark_sepia, "g": s.dark_grayscale,
                "active": !site.is_empty() && s.dark_for(&h, shields::system_dark()).is_some(),
                "site": site_state,
            })
        };
        let state = json!({
            "tabs": tabs,
            "url": url,
            "loading": tab.is_some_and(|t| t.loading),
            "blocked": tab.map(|t| t.blocked.get()).unwrap_or(0),
            "shieldOn": shield_on,
            "blockAds": s.block_ads,
            "listsReady": self.blocker.borrow().full,
            "update": self.update_ready,
            "theme": s.theme,
            "homeButton": s.home_button,
            "bookmarkBar": s.bookmark_bar,
            "bookmarks": bookmarks,
            "bookmarked": tab.is_some_and(|t| self.store.is_bookmarked(&t.url)),
            "canBack": can_back,
            "canForward": can_forward,
            "find": self.find_open,
            "lang": self.lang.code(),
            "split": self.split.is_some(),
            "site": settings::norm_host(site),
            "siteScriptsBlocked": !site.is_empty() && host_in(&s.script_blocked, site),
            "siteFarbling": if site.is_empty() { "off" } else { s.farbling_for(site) },
            "farbling": s.farbling,
            "suggest": s.address_suggestions,
            "noSearch": s.no_search,
            "vertical": s.vertical_tabs,
            "downloads": self.downloads.iter().rev().take(6).map(|d| self.download_view(d)).collect::<Vec<_>>(),
            "dlBubble": self.dl_bubble,
            "dlV2": self.settings.borrow().dl_box_v2,
            "bmEdit": self.bm_edit.as_ref().and_then(|(u, fresh)| {
                let from = self.bm_edit_from.as_deref();
                let b = self.store.bookmarks.iter().find(|b| &b.url == u && from.is_none_or(|f| b.folder == f))?;
                Some(json!({"url": b.url, "title": b.title, "folder": b.folder, "fresh": fresh, "folders": self.store.all_folders()}))
            }),
            "pwOffer": self.pw_offer.as_ref().map(|(u, user, _, update)| json!({"site": vault::site_of(u), "user": user, "update": update})),
            "toolbarCss": s.toolbar_css,
            "dark": dark,
            "codec": self.codec_state(&s),
            "sleepInfo": {
                "live": self.tabs.iter().filter(|t| t.webview.is_some()).count(),
                "asleep": self.tabs.iter().filter(|t| t.webview.is_none()).count(),
                "lists": self.sessions.iter().filter(|x| x.list).map(|x| x.tabs.len()).sum::<usize>(),
            },
            "memNote": self.mem_note.and_then(|(id, mb)| self.tab_index(id).filter(|&j| j == self.active).map(|_| json!({"mb": mb, "limit": s.bloat_mb}))),
            "video": tab.is_some_and(|t| video::is_video_page(&t.url) || (s.video_sniff && !t.media.is_empty())),
            "mediaCount": tab.map(|t| t.media.len()).unwrap_or(0),
            "recording": tab.is_some_and(|t| t.recording),
            "ext": self.ext_state(),
            "tr": tab.filter(|t| t.url.starts_with("http") && internal_page(&t.url).is_none()).map(|t| json!({
                "lang": t.page_lang, "on": t.tr.on, "to": t.tr.to, "busy": t.tr.busy, "done": t.tr.done, "total": t.tr.total,
                "err": t.tr.err, "device": t.tr.device, "engine": s.translate_engine,
                "auto": if s.translate_to == "auto" { translate::auto_target(&t.page_lang).to_string() } else { s.translate_to.clone() },
            })),
            "langs": translate::LANGS.iter().map(|l| json!([l.0, l.1, l.2])).collect::<Vec<_>>(),
            "pageTitle": tab.map(|t| t.title.clone()).unwrap_or_default(),
            "videoTools": [video::ytdlp(data_dir()).exists(), video::ffmpeg(data_dir()).exists()],
        });
        drop(s);
        let text = state.to_string();
        if text == self.last_render_key {
            return;
        }
        // Ikon (data URL) hanya dikirim saat berubah, terpisah dari keadaan yang berubah tiap detik.
        let icons = self.store.icons_for(self.store.bookmarks.iter().map(|b| b.url.as_str()).chain(self.tabs.iter().map(|t| t.url.as_str())));
        let icons_text = Value::Object(icons).to_string();
        if icons_text != self.last_icons_key {
            post_page(&self.toolbar, "icons", &icons_text, "window.ovner && ovner.icons");
            if let Some(sb) = &self.sidebar {
                post_page(sb, "icons", &icons_text, "window.ovner && ovner.icons");
            }
            self.last_icons_key = icons_text;
        }
        post_page(&self.toolbar, "render", &text, "window.ovner && ovner.render");
        if let Some(sb) = &self.sidebar {
            post_page(sb, "render", &text, "window.ovner && ovner.render");
        }
        if let Some(t) = tab {
            let title = if t.title.is_empty() { "Ovner".to_string() } else { format!("{} - Ovner", t.title) };
            self.window.set_title(&title);
        }
        self.last_render_key = text;
    }

    /// Potong toolbar ke baris toolbar + kotak overlay yang terbuka (logis → fisik).
    fn clip_toolbar(&self, rects: &[(f64, f64, f64, f64)]) {
        if rects.is_empty() || self.toolbar_over <= 0.0 {
            win::clip_webview(&self.toolbar, &[]);
            return;
        }
        let sf = self.window.scale_factor();
        let w = self.toolbar_rect().size.to_logical::<f64>(sf).width;
        let px = |v: f64| (v * sf).round() as i32;
        let mut out = vec![(0, 0, px(w), px(self.toolbar_h))];
        for &(x, y, rw, rh) in rects {
            out.push((px(x) - 2, px(y) - 2, px(rw) + 4, px(rh) + 4));
        }
        win::clip_webview(&self.toolbar, &out);
    }

    fn set_toolbar_height(&mut self, h: f64, over: f64) {
        let h = h.clamp(60.0, 640.0);
        let over = over.clamp(0.0, 900.0);
        if (h - self.toolbar_h).abs() > 0.5 {
            self.toolbar_h = h;
            self.toolbar_over = over;
            self.layout();
        } else if (over - self.toolbar_over).abs() > 0.5 {
            self.toolbar_over = over;
            let _ = self.toolbar.set_bounds(self.toolbar_rect());
        }
        if over > 0.0 {
            win::raise(&self.toolbar);
        }
    }

    fn download_view(&self, d: &Download) -> Value {
        let meta = self.dl_meta.get(&d.id);
        let left = (d.total - d.received).max(0) as u64;
        let eta = if d.speed > 0 && d.total > 0 { left / d.speed.max(1) } else { meta.map(|m| m.eta).unwrap_or(0) };
        let segs: Vec<Value> = if d.state == "progress" {
            self.dl_jobs.get(&d.id).map(|(j, _)| j.segments().into_iter().map(|(a, p, e, busy)| json!([a, p, e, busy])).collect()).unwrap_or_default()
        } else {
            Vec::new()
        };
        json!({"id": d.id, "name": d.name, "url": d.url, "path": d.path, "total": d.total, "received": d.received, "state": d.state, "time": d.time,
            "engine": d.engine, "speed": d.speed, "video": d.video, "later": d.vspec.is_some(), "error": d.error, "subRetry": d.subs_retry.is_some() && d.state == "done",
            "subExtract": d.state == "done" && d.subs_retry.is_none() && is_video_file(&d.path) && Path::new(&d.path).exists(),
            "note": self.dl_meta.get(&d.id).map(|m| m.note.clone()).unwrap_or_default(),
            "confirm": meta.is_some_and(|m| m.confirm.is_some()),
            "conns": if meta.is_some_and(|m| m.pdf) {
                // PDF: respons halaman + koneksi kedua Ovner yang masih berjalan.
                let lanes = self.pdf_race.get(&d.id).map_or(0, |r| r.lanes_running());
                (usize::from(!meta.is_some_and(|m| m.stream_dead && !m.race_won)) + lanes).max(1)
            } else {
                d.conns
            },
            "connecting": meta.is_some_and(|m| m.connecting),
            "pdf": meta.is_some_and(|m| m.pdf),
            "resumable": meta.and_then(|m| m.resumable),
            "eta": eta, "elapsed": meta.and_then(|m| m.started).map(|t| t.elapsed().as_secs()).unwrap_or(0),
            "server": meta.map(|m| m.server.clone()).unwrap_or(Value::Null), "segs": segs,
            "folder": Path::new(&d.path).parent().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
            "kind": file_kind(if Path::new(&d.path).extension().is_some() { &d.path } else { &d.name }),
            "shown": Path::new(&d.path).file_name().filter(|_| Path::new(&d.path).extension().is_some()).map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| d.name.clone()),
            "exists": d.state == "done" && Path::new(&d.path).exists()})
    }

    fn save_downloads(&self) {
        // Setiap unduhan yang baru selesai/gagal dicatat sekali (semua mesin lewat sini):
        // ukuran, lama, kecepatan rata-rata, mesin.
        static SEEN: std::sync::Mutex<Option<HashMap<u64, String>>> = std::sync::Mutex::new(None);
        if let Ok(mut seen) = SEEN.lock() {
            let seen = seen.get_or_insert_with(HashMap::new);
            for d in &self.downloads {
                let prev = seen.insert(d.id, d.state.clone());
                // Hidup sebelumnya, atau unduhan baru di sesi ini yang langsung selesai.
                let began = store::now().saturating_sub(self.started.elapsed().as_secs());
                let was_live = matches!(prev.as_deref(), Some("progress" | "paused")) || (prev.is_none() && d.time >= began);
                if !was_live || prev.as_deref() == Some(d.state.as_str()) {
                    continue;
                }
                let secs = store::now().saturating_sub(d.time).max(1);
                let mb = d.received.max(0) as f64 / 1_048_576.0;
                let how = if d.video { "yt-dlp" } else if self.dl_meta.get(&d.id).is_some_and(|m| m.pdf) { "PDF" } else if d.engine { "mesin Ovner" } else { "WebView2" };
                match d.state.as_str() {
                    "done" => {
                        metrics::count("unduhan_selesai", 1);
                        metrics::count("mb_diunduh", mb as u64);
                        log(&format!("[unduh] selesai: {} ({mb:.1} MB, {secs} dtk, {:.2} MB/dtk, {how}){}", d.name, mb / secs as f64, if d.error.is_empty() { String::new() } else { format!(" · catatan: {}", d.error) }));
                    }
                    "failed" => {
                        metrics::count("unduhan_gagal", 1);
                        let by_user = self.dl_meta.get(&d.id).is_some_and(|m| m.user_cancel);
                        log(&format!("[unduh] {}: {} ({mb:.1} MB diterima, {how}){}", if by_user { "INFO: dibatalkan pengguna" } else { "GALAT: gagal/dibatalkan" }, d.name, if d.error.is_empty() { String::new() } else { format!(": {}", d.error) }));
                    }
                    _ => {}
                }
            }
        }
        let keep: Vec<&Download> = self.downloads.iter().rev().take(300).collect::<Vec<_>>().into_iter().rev().collect();
        if let Ok(t) = serde_json::to_string(&keep) {
            let _ = store::write_atomic(&data_dir().join("downloads.json"), t.as_bytes(), false);
        }
    }

    fn on_download(&mut self, tab: u64, ev: win::DlEvent) {
        match ev {
            win::DlEvent::Log(text) => {
                log(&text);
                return;
            }
            win::DlEvent::Confirm { check, path, ext, origin } => {
                self.pending_confirms.push((check, tab, path, ext, origin, Instant::now()));
                self.apply_pending_confirms();
                return;
            }
            win::DlEvent::Crx { url, name } => {
                match extensions::crx_id(&url, &name) {
                    Some(eid) => {
                        log(&format!("[ekstensi] unduhan .crx dari halaman dicegat (Chromium memblokirnya), dipasang lewat Ovner: {eid}"));
                        // Dari server Google: unduh ulang lewat jalur Web Store Ovner; dari situs lain
                        // (toko ekstensi lain, server uji): pakai alamat itu.
                        let google = url.contains("google.com/") || url.contains("googleusercontent.com/");
                        self.ext_install(&eid, (!google).then(|| url.clone()), false);
                    }
                    None => log(&format!("[ekstensi] PERINGATAN: unduhan .crx dicegat tetapi ID ekstensinya tidak dikenali: {}", display_url(&url))),
                }
                return;
            }
            win::DlEvent::Waiting { id, url } => {
                // Ditampilkan bila server belum menjawab setelah sebentar (lihat on_tick), supaya
                // halaman biasa yang alamatnya berisi "download" tidak berkedip di daftar.
                self.dl_waiting.insert(id, (tab, url, Instant::now()));
                return;
            }
            win::DlEvent::WaitEnd { id } => {
                self.dl_waiting.remove(&id);
                self.drop_waiting_entry(id);
                // Ternyata bukan PDF: hentikan jalur yang dimulai lebih awal.
                if let Some(r) = self.pdf_race.remove(&id) {
                    r.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
                    log("PDF: jalur awal dihentikan (server tidak mengirim PDF)");
                }
                return;
            }
            win::DlEvent::Race { id, url, cookie, referer, user_agent, total } => {
                let early = total < 0;
                if early && !self.pdf_learned.contains(&pdf_key(&url)) {
                    // Belum pernah menghasilkan PDF besar: tunggu jawaban server dulu.
                    return;
                }
                if let Some(r) = self.pdf_race.get(&id) {
                    // Sudah dimulai lebih awal (tahap permintaan): cukup.
                    if r.started || early {
                        return;
                    }
                }
                let ua = if user_agent.is_empty() {
                    self.tab_index(tab).and_then(|i| self.tabs[i].webview.as_ref().map(win::user_agent)).unwrap_or_default()
                } else {
                    user_agent
                };
                let mut headers = Vec::new();
                if !cookie.is_empty() {
                    headers.push(("Cookie".to_string(), cookie));
                }
                if referer.starts_with("http") {
                    headers.push(("Referer".to_string(), referer));
                }
                headers.push(("Accept".to_string(), "application/pdf,*/*".to_string()));
                // Kecil (selesai beberapa detik) tidak perlu koneksi kedua: tunggu sebentar dulu.
                // Besar: langsung, karena server butuh waktu lagi untuk membuat berkasnya.
                let wait = if total > 0 && total < 2 * 1_048_576 { 15 } else { 0 };
                if early {
                    log(&format!("PDF: alamat ini dulu menghasilkan PDF besar, jalur Ovner dimulai bersamaan dengan halaman: {url}"));
                }
                let base = self.downloads.iter().find(|d| d.id == id && !d.path.is_empty()).map(|d| d.path.clone()).unwrap_or_else(|| {
                    let mut dir = self.download_dir();
                    if sort_downloads_here(&self.settings.borrow(), &dir) {
                        dir = dir.join("Documents");
                    }
                    let _ = std::fs::create_dir_all(&dir);
                    dir.join(format!(".ovner-pdf-{id}")).display().to_string()
                });
                self.pdf_race.insert(
                    id,
                    PdfRace {
                        base,
                        req: dlengine::Request { url, user_agent: ua, headers, if_range: None, wait_secs: 180 },
                        due: Instant::now() + Duration::from_secs(wait),
                        started: false,
                        cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                        lanes: vec![Lane::default(); RACE_LANES],
                        received: 0,
                        finished: false,
                        t0: None,
                        decided: false,
                        restarted: false,
                    },
                );
                return;
            }
            win::DlEvent::Offer { id, url, path, total, cookie } => {
                self.popup_started_download(tab, &url);
                // Uji server di latar: Range didukung → mesin unduh Ovner, selain itu WebView2.
                let (ua, referer) = self
                    .tab_index(tab)
                    .map(|i| {
                        let t = &self.tabs[i];
                        (t.webview.as_ref().map(win::user_agent).unwrap_or_default(), t.page.borrow().clone())
                    })
                    .unwrap_or_default();
                let mut headers = Vec::new();
                if !cookie.is_empty() {
                    headers.push(("Cookie".to_string(), cookie));
                }
                if referer.starts_with("http") {
                    headers.push(("Referer".to_string(), referer));
                }
                // Langsung tampil di gelembung (Menghubungkan…) supaya terasa instan, sambil
                // server diuji di latar.
                let name = Path::new(&path).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| url.clone());
                self.downloads.push(Download {
                    id,
                    url: url.clone(),
                    path: path.clone(),
                    name,
                    total,
                    received: 0,
                    state: "progress".into(),
                    time: store::now(),
                    engine: false,
                    speed: 0,
                    conns: 0,
                    video: false,
                    vspec: None,
                    error: String::new(),
                    subs_retry: None,
                    tab: 0,
                });
                self.dl_meta.entry(id).or_default().connecting = true;
                self.dl_bubble = true;
                self.download_started(id);
                self.last_render_key.clear();
                self.render();
                let req = dlengine::Request { url, user_agent: ua, headers, if_range: None, wait_secs: 0 };
                let p = self.proxy.clone();
                std::thread::spawn(move || {
                    let mut req = req;
                    let r = dlengine::probe(&req).map(|pr| {
                        // Semua koneksi ke mirror yang sama (yang menjawab uji ini). Server seperti
                        // mirror Parrot/SourceForge mengalihkan tiap permintaan ke mirror berbeda.
                        if let Some(u) = pr.url {
                            req.redirect_to(u);
                        }
                        req.if_range = pr.validator;
                        pr.total
                    });
                    send(&p, UserEvent::DlProbe(id, tab, req, path, r));
                });
                return;
            }
            win::DlEvent::Started { id, url, path, total } => {
                self.dl_waiting.remove(&id);
                {
                    let from = self.tab_index(tab).map(|i| if self.tabs[i].popup { "tab pop-up" } else { "tab" }).unwrap_or("tab lain");
                    let fname = Path::new(&path).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                    let size = if total > 0 { format!("{:.1} MB", total as f64 / 1_048_576.0) } else { "ukuran belum diketahui".into() };
                    log(&format!("[unduh] mulai: {fname} ({size}, {}, dari {from})", dl_source_kind(&url)));
                }
                if let Some(i) = self.tab_index(tab) {
                    self.tabs[i].downloads_live += 1;
                }
                self.popup_started_download(tab, &url);
                if let Some(d) = self.downloads.iter_mut().rev().find(|d| d.id == id) {
                    d.tab = tab;
                }
                let name = Path::new(&path).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| url.clone());
                {
                    let m = self.dl_meta.entry(id).or_default();
                    m.connecting = false;
                    if win::is_pdf_stream(id) {
                        m.pdf = true;
                        m.resumable = Some(false);
                    }
                }
                if self.dl_meta.get(&id).is_some_and(|m| m.pdf) && total >= 2 * 1_048_576 && self.pdf_learned.insert(pdf_key(&url)) {
                    if let Ok(t) = serde_json::to_string(&self.pdf_learned) {
                        let _ = store::write_atomic(&data_dir().join("pdf_endpoints.json"), t.as_bytes(), false);
                    }
                }
                self.connecting_done(id);
                if let Some(d) = self.downloads.iter_mut().rev().find(|d| d.id == id) {
                    // Sudah ditampilkan saat menguji server: lanjut dengan WebView2.
                    d.path = path;
                    d.name = name;
                    d.total = total;
                    self.download_started(id);
                    self.refresh_pages("downloads");
                    self.last_render_key.clear();
                    self.render();
                    return;
                }
                self.downloads.push(Download {
                    id,
                    url,
                    path,
                    name,
                    total,
                    received: 0,
                    state: "progress".into(),
                    time: store::now(),
                    engine: false,
                    speed: 0,
                    conns: 0,
                    video: false,
                    vspec: None,
                    error: String::new(),
                    subs_retry: None,
                    tab: 0,
                });
                self.dl_bubble = true;
                self.download_started(id);
            }
            win::DlEvent::Progress { id, received, total } => {
                // PDF: tampilkan yang paling jauh dari pembacaan respons dan koneksi kedua.
                let received = if let Some(m) = self.dl_meta.get_mut(&id).filter(|m| m.pdf) {
                    m.stream_received = received;
                    received.max(self.pdf_race.get(&id).map_or(0, |r| r.received as i64))
                } else {
                    received
                };
                let meta = self.dl_meta.entry(id).or_default();
                let now = Instant::now();
                let mut speed = None;
                if let Some((t0, b0)) = meta.last {
                    let dt = now.duration_since(t0).as_secs_f64();
                    if dt > 0.2 {
                        speed = Some(((received - b0).max(0) as f64 / dt) as u64);
                    }
                }
                meta.last = Some((now, received));
                if let Some(d) = self.downloads.iter_mut().rev().find(|d| d.id == id) {
                    d.received = received;
                    d.total = total;
                    if let Some(sp) = speed {
                        d.speed = if d.speed == 0 { sp } else { (d.speed * 2 + sp) / 3 };
                    }
                }
            }
            win::DlEvent::Done { id, ok, path, received } => {
                if self.pdf_stream_done(id, tab, ok) {
                    return;
                }
                self.trim_after_download();
                if self.dl_forced.remove(&id) {
                    if self.rescue_finish.contains_key(&id) {
                        self.finish_rescue(id);
                        return;
                    }
                    // Sudah ditandai batal paksa (jumlah unduhan tab sudah dikurangi).
                    self.refresh_pages("downloads");
                    self.last_render_key.clear();
                    self.render();
                    return;
                }
                if let Some(f) = self.dl_rescue.get(&id) {
                    // WebView2 selesai lebih dulu: hentikan koneksi cadangan.
                    f.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                if let Some(i) = self.tab_index(tab) {
                    self.tabs[i].downloads_live = self.tabs[i].downloads_live.saturating_sub(1);
                }
                self.close_finished_popup(tab);
                if let Some(d) = self.downloads.iter_mut().rev().find(|d| d.id == id) {
                    d.state = if ok { "done".into() } else { "failed".into() };
                    d.received = received;
                    if !path.is_empty() {
                        d.name = Path::new(&path).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| d.name.clone());
                        d.path = path;
                    }
                }
                self.save_downloads();
                self.update_priority();
            }
        }
        self.refresh_pages("downloads");
        self.last_render_key.clear();
        self.render();
    }

    /// Mulai jalur koneksi Ovner untuk PDF yang sudah waktunya (dipanggil tiap 2 detik).
    fn start_due_races(&mut self) {
        let due: Vec<u64> = self.pdf_race.iter().filter(|(_, r)| !r.started && !r.finished && Instant::now() >= r.due).map(|(id, _)| *id).collect();
        for id in due {
            let entry = self.downloads.iter().find(|d| d.id == id);
            if entry.is_some_and(|d| d.state != "progress") {
                self.pdf_race.remove(&id);
                continue;
            }
            let Some(r) = self.pdf_race.get_mut(&id) else { continue };
            let base = r.base.clone();
            r.started = true;
            log(&format!("PDF: {RACE_LANES} jalur koneksi Ovner (WinHTTP) dimulai untuk {}", r.req.url));
            for lane in 0..RACE_LANES {
                let race_path = PathBuf::from(format!("{base}.ovnerrace{lane}"));
                let (req, cancel, p) = (r.req.clone(), r.cancel.clone(), self.proxy.clone());
                std::thread::spawn(move || {
                    // Jalur berikutnya sedikit belakangan: tidak diputus server di saat yang sama.
                    std::thread::sleep(Duration::from_secs(lane as u64 * 4));
                    let mut last = String::new();
                    for attempt in 1..=3u32 {
                        if cancel.load(std::sync::atomic::Ordering::SeqCst) {
                            break;
                        }
                        send(&p, UserEvent::PdfRace(id, RaceMsg::Attempt(lane, attempt)));
                        let p2 = p.clone();
                        match dlengine::fetch_whole(&req, &race_path, true, &cancel, move |g| send(&p2, UserEvent::PdfRace(id, RaceMsg::Progress(lane, g)))) {
                            Ok(n) => {
                                send(&p, UserEvent::PdfRace(id, RaceMsg::Done(lane, Ok(n))));
                                return;
                            }
                            Err(e) => {
                                last = e;
                                if cancel.load(std::sync::atomic::Ordering::SeqCst) {
                                    break;
                                }
                                send(&p, UserEvent::PdfRace(id, RaceMsg::Failed(lane, format!("percobaan {attempt}: {last}"))));
                                std::thread::sleep(Duration::from_secs(2));
                            }
                        }
                    }
                    let _ = std::fs::remove_file(&race_path);
                    send(&p, UserEvent::PdfRace(id, RaceMsg::Done(lane, Err(last))));
                });
            }
        }
    }

    /// Setelah jalur Ovner menerima data ±10 detik: bila jelas lebih cepat dari respons halaman,
    /// respons halaman dihentikan (dan sebaliknya), supaya batas koneksi server dipakai yang
    /// lebih cepat selesai.
    fn decide_races(&mut self) {
        let mut stop_stream = Vec::new();
        for (id, r) in self.pdf_race.iter_mut() {
            if r.decided || r.finished || !r.started {
                continue;
            }
            let Some((t0, s0)) = r.t0 else { continue };
            let dt = t0.elapsed().as_secs_f64();
            if dt < 10.0 {
                continue;
            }
            let Some(d) = self.downloads.iter().find(|d| d.id == *id && d.state == "progress") else { continue };
            let Some(m) = self.dl_meta.get(id) else { continue };
            r.decided = true;
            if d.total <= 0 || m.stream_dead {
                continue;
            }
            // Jalur Ovner tercepat.
            let (best_rate, best_got) = r
                .lanes
                .iter()
                .filter(|l| !l.done)
                .filter_map(|l| l.t0.map(|t| (l.received as f64 / t.elapsed().as_secs_f64().max(1.0), l.received)))
                .fold((0.0f64, 0u64), |a, b| if b.0 > a.0 { b } else { a });
            let stream_rate = (m.stream_received - s0).max(0) as f64 / dt;
            let eta_race = (d.total as f64 - best_got as f64).max(0.0) / best_rate.max(1.0);
            let eta_stream = (d.total - m.stream_received).max(0) as f64 / stream_rate.max(1.0);
            log(&format!(
                "PDF: respons halaman {:.0} KB/dtk (sisa {:.0} dtk), jalur Ovner tercepat {:.0} KB/dtk (sisa {:.0} dtk)",
                stream_rate / 1024.0,
                eta_stream,
                best_rate / 1024.0,
                eta_race
            ));
            if eta_race < eta_stream * 0.8 {
                stop_stream.push(*id);
            } else if eta_stream < eta_race * 0.8 {
                log("PDF: jalur Ovner dihentikan (respons halaman lebih cepat selesai)");
                r.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
                r.finished = true;
                r.received = 0;
            }
        }
        for id in stop_stream {
            log("PDF: respons halaman dihentikan (jalur Ovner lebih cepat selesai)");
            win::cancel_download(id);
        }
    }

    /// Kabar jalur koneksi Ovner untuk PDF.
    fn on_pdf_race(&mut self, id: u64, m: RaceMsg) {
        match m {
            RaceMsg::Attempt(lane, n) => {
                if n > 1 {
                    log(&format!("PDF: jalur {} diulang (percobaan {n})", lane + 1));
                }
                if let Some(l) = self.pdf_race.get_mut(&id).and_then(|r| r.lanes.get_mut(lane)) {
                    l.received = 0;
                    l.t0 = None;
                }
                return;
            }
            RaceMsg::Failed(lane, e) => {
                log(&format!("PDF: jalur {} gagal, {e}", lane + 1));
                if let Some(r) = self.pdf_race.get_mut(&id) {
                    if let Some(l) = r.lanes.get_mut(lane) {
                        l.received = 0;
                        l.t0 = None;
                    }
                    r.received = r.lanes.iter().map(|l| l.received).max().unwrap_or(0);
                }
                return;
            }
            RaceMsg::Progress(lane, g) => {
                let stream = self.dl_meta.get(&id).map_or(0, |m| m.stream_received);
                if let Some(r) = self.pdf_race.get_mut(&id) {
                    if r.finished {
                        return;
                    }
                    if let Some(l) = r.lanes.get_mut(lane) {
                        l.received = g;
                        if g > 0 && l.t0.is_none() {
                            l.t0 = Some(Instant::now());
                        }
                    }
                    if g > 0 && r.t0.is_none() {
                        r.t0 = Some((Instant::now(), stream));
                    }
                    r.received = r.lanes.iter().map(|l| l.received).max().unwrap_or(0);
                }
                let best = self.pdf_race.get(&id).map_or(0, |r| r.received) as i64;
                let shown = if self.dl_meta.get(&id).is_some_and(|m| m.stream_dead) { best } else { stream.max(best) };
                let now = Instant::now();
                let meta = self.dl_meta.entry(id).or_default();
                let mut speed = None;
                if let Some((t0, b0)) = meta.last {
                    let dt = now.duration_since(t0).as_secs_f64();
                    if dt > 0.5 {
                        speed = Some(((shown - b0).max(0) as f64 / dt) as u64);
                        meta.last = Some((now, shown));
                    }
                } else {
                    meta.last = Some((now, shown));
                }
                if let Some(d) = self.downloads.iter_mut().rev().find(|d| d.id == id && d.state == "progress") {
                    d.received = shown;
                    if let Some(sp) = speed {
                        d.speed = if d.speed == 0 { sp } else { (d.speed * 2 + sp) / 3 };
                    }
                }
                return;
            }
            RaceMsg::Done(lane, res) => {
                let base = self.pdf_race.get(&id).map(|r| r.base.clone());
                let race_path = base.as_ref().map(|b| PathBuf::from(format!("{b}.ovnerrace{lane}")));
                if let Some(l) = self.pdf_race.get_mut(&id).and_then(|r| r.lanes.get_mut(lane)) {
                    l.done = true;
                }
                let active = self.downloads.iter().any(|d| d.id == id && d.state == "progress");
                match res {
                    Ok(n) if active => {
                        let Some(pos) = self.downloads.iter().position(|d| d.id == id) else { return };
                        if self.downloads[pos].path.is_empty() {
                            // Jalur awal selesai sebelum halaman menjawab: nama dari alamat.
                            let url = self.downloads[pos].url.clone();
                            let mut dir = self.download_dir();
                            if sort_downloads_here(&self.settings.borrow(), &dir) {
                                dir = dir.join("Documents");
                            }
                            let p = free_download_path(&dir.join(dlengine::pdf_name("", &url)));
                            self.downloads[pos].name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                            self.downloads[pos].path = p.display().to_string();
                        }
                        let final_path = self.downloads[pos].path.clone();
                        let _ = std::fs::remove_file(&final_path);
                        let moved = race_path.as_ref().is_some_and(|rp| std::fs::rename(rp, &final_path).is_ok());
                        if !moved {
                            log(&format!("PDF: hasil jalur {} tidak bisa dipindah ke {final_path}", lane + 1));
                            return;
                        }
                        let secs = self.dl_meta.get(&id).and_then(|m| m.started).map_or(0.0, |t| t.elapsed().as_secs_f64());
                        log(&format!("PDF tersimpan lewat jalur {}: {final_path} ({} KB, {:.0} dtk sejak dibuka)", lane + 1, n / 1024, secs));
                        if let Some(m) = self.dl_meta.get_mut(&id) {
                            m.race_won = true;
                        }
                        // Jalur lain berhenti (berkasnya dihapus oleh jalur itu sendiri).
                        if let Some(r) = self.pdf_race.get_mut(&id) {
                            r.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
                            r.finished = true;
                        }
                        let d = &mut self.downloads[pos];
                        d.state = "done".into();
                        d.received = n as i64;
                        d.total = n as i64;
                        d.speed = 0;
                        // Hentikan pembacaan respons (halaman pop-up lalu ditutup).
                        win::cancel_download(id);
                        self.save_downloads();
                        self.trim_after_download();
                        self.update_priority();
                    }
                    Ok(_) => {
                        // Sudah selesai lewat jalur lain / respons halaman.
                        if let Some(rp) = race_path {
                            let _ = std::fs::remove_file(rp);
                        }
                    }
                    Err(e) => {
                        let all_done = self.pdf_race.get(&id).is_none_or(|r| r.lanes.iter().all(|l| l.done));
                        if !e.is_empty() && e != "dibatalkan" {
                            log(&format!("PDF: jalur {} berhenti ({e})", lane + 1));
                        }
                        if all_done {
                            if let Some(r) = self.pdf_race.get_mut(&id) {
                                r.finished = true;
                            }
                            let dead = self.dl_meta.get(&id).is_some_and(|m| m.stream_dead);
                            if dead && active {
                                if let Some(d) = self.downloads.iter_mut().find(|d| d.id == id) {
                                    d.state = "failed".into();
                                    d.speed = 0;
                                }
                                log("PDF gagal: semua jalur berhenti");
                                self.save_downloads();
                                self.update_priority();
                            }
                        }
                    }
                }
            }
        }
        self.refresh_pages("downloads");
        self.last_render_key.clear();
        self.render();
    }

    /// Pembacaan respons PDF berakhir. True bila sudah ditangani di sini (jangan ubah status):
    /// koneksi kedua sudah menang, atau masih berjalan setelah pembacaan respons gagal.
    fn pdf_stream_done(&mut self, id: u64, tab: u64, ok: bool) -> bool {
        let Some(m) = self.dl_meta.get(&id).filter(|m| m.pdf) else { return false };
        let (won, user) = (m.race_won, m.user_cancel);
        let mut race_running = self.pdf_race.get(&id).is_some_and(|r| !r.finished);
        // Jalur Ovner sempat dihentikan karena respons halaman lebih cepat, lalu respons halaman
        // putus: jalankan jalur Ovner lagi (sekali) daripada gagal.
        if !ok && !won && !user && !race_running {
            if let Some(r) = self.pdf_race.get_mut(&id).filter(|r| r.started && !r.restarted) {
                r.restarted = true;
                r.started = false;
                r.finished = false;
                r.decided = true;
                r.t0 = None;
                r.received = 0;
                r.lanes = vec![Lane::default(); RACE_LANES];
                r.cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
                r.due = Instant::now();
                race_running = true;
                log("PDF: respons halaman putus, jalur Ovner dijalankan lagi");
            }
        }
        if ok {
            // Pembacaan respons menang: hentikan koneksi kedua.
            if let Some(r) = self.pdf_race.get_mut(&id) {
                r.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
                r.finished = true;
            }
            return false;
        }
        if !(won || (race_running && !user)) {
            return false;
        }
        // Tab pop-up boleh ditutup; unduhan diteruskan koneksi kedua (atau sudah selesai).
        if let Some(i) = self.tab_index(tab) {
            self.tabs[i].downloads_live = self.tabs[i].downloads_live.saturating_sub(1);
        }
        self.close_finished_popup(tab);
        if !won {
            if let Some(m) = self.dl_meta.get_mut(&id) {
                m.stream_dead = true;
            }
            log("PDF: pembacaan respons berhenti, diteruskan koneksi kedua");
            // Belum dimulai: mulai sekarang juga.
            if let Some(r) = self.pdf_race.get_mut(&id) {
                r.due = Instant::now();
            }
            self.start_due_races();
        }
        self.refresh_pages("downloads");
        self.last_render_key.clear();
        self.render();
        true
    }

    /// Folder unduhan (setelan, atau Downloads pengguna).
    fn download_dir(&self) -> PathBuf {
        let d = self.settings.borrow().download_dir.trim().to_string();
        if d.is_empty() {
            std::env::var_os("USERPROFILE").map(|h| PathBuf::from(h).join("Downloads")).unwrap_or_else(|| data_dir().to_path_buf())
        } else {
            PathBuf::from(d)
        }
    }

    /// Hapus tampilan "menunggu server" yang ternyata bukan unduhan.
    fn drop_waiting_entry(&mut self, id: u64) {
        let connecting = self.dl_meta.get(&id).is_some_and(|m| m.connecting);
        if let Some(pos) = self.downloads.iter().position(|d| d.id == id && d.state == "progress") {
            if connecting {
                self.downloads.remove(pos);
                self.dl_meta.remove(&id);
                self.save_downloads();
                self.refresh_pages("downloads");
                self.last_render_key.clear();
                self.render();
            }
        }
    }

    /// Tampilkan halaman yang sudah menunggu server lebih dari 1,5 detik sebagai unduhan
    /// ("Menghubungkan…" dengan waktu berjalan), sebelum byte pertama datang.
    fn promote_waiting(&mut self) {
        // Tab-nya sudah ditutup: lupakan.
        let gone: Vec<u64> = self.dl_waiting.iter().filter(|(_, w)| self.tab_index(w.0).is_none()).map(|(k, _)| *k).collect();
        for k in gone {
            self.dl_waiting.remove(&k);
            self.drop_waiting_entry(k);
        }
        let due: Vec<(u64, u64, String)> = self
            .dl_waiting
            .iter()
            .filter(|(id, (_, _, t))| t.elapsed() >= Duration::from_millis(1500) && !self.downloads.iter().any(|d| d.id == **id))
            .map(|(id, (tab, url, _))| (*id, *tab, url.clone()))
            .collect();
        for (id, _tab, url) in due {
            let name = url.split(['?', '#']).next().unwrap_or("").rsplit('/').find(|s| !s.is_empty()).unwrap_or("unduhan").to_string();
            self.downloads.push(Download {
                id,
                url: url.clone(),
                path: String::new(),
                name,
                total: 0,
                received: 0,
                state: "progress".into(),
                time: store::now(),
                engine: false,
                speed: 0,
                conns: 0,
                video: false,
                vspec: None,
                error: String::new(),
                subs_retry: None,
                tab: 0,
            });
            let started = self.dl_waiting.get(&id).map(|w| w.2);
            let m = self.dl_meta.entry(id).or_default();
            m.connecting = true;
            m.started = started;
            self.dl_bubble = true;
            self.download_started(id);
            log(&format!("menunggu server membuat berkas: {url}"));
            self.last_render_key.clear();
            self.render();
        }
    }

    /// Server mulai mengirim: tampilan "menunggu" menjadi unduhan berjalan.
    fn connecting_done(&mut self, id: u64) {
        if let Some(m) = self.dl_meta.get_mut(&id) {
            m.connecting = false;
        }
        self.update_priority();
    }

    /// PDF (satu koneksi, dari respons halaman) didahulukan: unduhan mesin Ovner yang lain
    /// dijeda sementara supaya tidak berebut bandwidth (dulu PDF kartu SIPP hanya ±35 KB/dtk
    /// karena ISO 8 koneksi berjalan bersamaan, lalu server memutus sebelum selesai).
    fn update_priority(&mut self) {
        let pdf = self.downloads.iter().any(|d| d.state == "progress" && self.dl_meta.get(&d.id).is_some_and(|m| m.pdf));
        if pdf {
            for (id, (job, _)) in &self.dl_jobs {
                if !job.paused() && !self.dl_yield.contains(id) && !self.dl_no_yield.contains(id) {
                    job.pause();
                    self.dl_yield.insert(*id);
                    log(&format!("unduhan {id} dijeda sementara: PDF didahulukan"));
                }
            }
        } else if !self.dl_yield.is_empty() {
            for id in std::mem::take(&mut self.dl_yield) {
                if let Some((job, _)) = self.dl_jobs.get(&id) {
                    job.resume();
                    log(&format!("unduhan {id} dilanjutkan"));
                }
            }
            self.dl_no_yield.clear();
        }
    }

    /// Ada unduhan berjalan (atau halaman yang menunggu server membuat berkas).
    fn downloading(&self) -> bool {
        !self.dl_waiting.is_empty() || self.downloads.iter().any(|d| d.state == "progress")
    }

    /// Mode efisiensi Windows hanya saat Ovner di latar DAN tidak sedang mengunduh: EcoQoS dan
    /// prioritas rendah juga memperlambat proses jaringan WebView2 dan pembacaan PDF.
    fn refresh_eco(&mut self) {
        let want = self.all_background() && self.settings.borrow().efficiency_mode && !self.downloading();
        if want != self.eco_on {
            win::set_background_mode(want);
            self.eco_on = want;
            // Semua proses baru saja diatur ulang: mode efisiensi per proses dihitung lagi.
            self.eco_pids.clear();
            self.eco_at = Instant::now() - Duration::from_secs(60);
        }
    }

    /// Unduhan dimulai dari tab pop-up yang tidak menampilkan halaman (mis. tombol "Download
    /// Kartu" SIPP yang membuka tab baru): kembali ke tab sebelumnya, dan tutup tab kosong itu
    /// setelah unduhannya selesai (menutupnya sekarang membatalkan unduhan WebView2).
    fn popup_started_download(&mut self, tab: u64, url: &str) {
        let Some(i) = self.tab_index(tab) else { return };
        let t = &self.tabs[i];
        let blank = t.url.is_empty() || t.url == "about:blank" || t.url == url || t.title.is_empty();
        if !t.popup || !blank || t.close_after_dl {
            return;
        }
        self.tabs[i].close_after_dl = true;
        if self.active == i {
            let prev = (0..self.tabs.len()).filter(|&j| j != i).max_by_key(|&j| self.tabs[j].last_active);
            if let Some(j) = prev {
                self.activate(j);
            }
        }
    }

    /// Tutup tab pop-up kosong yang unduhannya sudah tidak berjalan lagi.
    fn close_finished_popup(&mut self, tab: u64) {
        if let Some(i) = self.tab_index(tab) {
            if self.tabs[i].close_after_dl && self.tabs[i].downloads_live == 0 && self.tabs.len() > 1 {
                self.close_tab(i);
            }
        }
    }

    /// Unduhan baru dimulai: catat waktu dan cari server (IP, negara, kota, jarak) di latar.
    fn download_started(&mut self, id: u64) {
        // Catat sekarang juga, supaya tidak hilang bila Ovner mati sebelum unduhan selesai.
        self.save_downloads();
        let meta = self.dl_meta.entry(id).or_default();
        if meta.started.is_none() {
            meta.started = Some(Instant::now());
        }
        if !meta.server.is_null() {
            return;
        }
        meta.server = json!({});
        let lookup_url = meta.lookup_url.clone();
        let lookup = self.settings.borrow().dl_server_info;
        let Some(d) = self.downloads.iter().rev().find(|d| d.id == id) else { return };
        let Some(host) = host_of(if lookup_url.is_empty() { &d.url } else { &lookup_url }) else { return };
        let p = self.proxy.clone();
        std::thread::spawn(move || {
            use std::net::ToSocketAddrs;
            let addr = (host.as_str(), 443).to_socket_addrs().ok().and_then(|mut a| a.next());
            let ip = addr.map(|a| a.ip().to_string()).unwrap_or_default();
            // Ping = waktu membuka koneksi TCP ke server (seperti kolom "Server" di IDM/MDM).
            let ping = addr.and_then(|a| {
                let t = Instant::now();
                std::net::TcpStream::connect_timeout(&a, Duration::from_secs(3)).ok().map(|_| t.elapsed().as_millis() as u64)
            });
            send(&p, UserEvent::DlServer(id, json!({"host": host, "ip": ip, "ping": ping})));
            if !lookup || ip.is_empty() {
                return;
            }
            // Lokasi server dan jarak dari lokasi kita (keduanya dari ipwho.is, hanya alamat IP).
            let Some(v) = dlengine::get_text(&format!("https://ipwho.is/{ip}")).and_then(|t| serde_json::from_str::<Value>(&t).ok()) else { return };
            let mut info = json!({
                "host": host, "ip": ip, "ping": ping,
                "country": v["country"], "code": v["country_code"], "city": v["city"],
                "org": v["connection"]["org"].as_str().or(v["connection"]["isp"].as_str()).unwrap_or(""),
            });
            if let (Some(la), Some(lo), Some((ma, mo))) = (v["latitude"].as_f64(), v["longitude"].as_f64(), my_location()) {
                info["km"] = json!(haversine_km(ma, mo, la, lo).round());
            }
            send(&p, UserEvent::DlServer(id, info));
        });
    }

    /// Unduh video halaman aktif dengan yt-dlp (kualitas: "best", "720", "audio").
    /// Folder simpan bawaan untuk video/audio (Video/Music bila Download box v2).
    fn video_dir(&self, audio: bool) -> PathBuf {
        let out = self.download_dir();
        if sort_downloads_here(&self.settings.borrow(), &out) {
            out.join(if audio { "Music" } else { "Video" })
        } else {
            out
        }
    }

    /// Buka dialog "Unduh video dari halaman" (seperti Mister Download Manager) untuk `url`
    /// (kosong = alamat tab aktif), lalu telusuri formatnya dengan yt-dlp.
    fn open_video_dialog(&mut self, url: &str) {
        let url = if url.is_empty() { self.tabs.get(self.active).map(|t| t.url.clone()).unwrap_or_default() } else { url.to_string() };
        if !url.starts_with("http") {
            return;
        }
        self.video_req += 1;
        self.video_win = self.win_no;
        let v = json!({
            "open": true, "loading": true, "url": url,
            "title": self.tabs.get(self.active).map(|t| t.title.clone()).unwrap_or_default(),
            "videoDir": self.video_dir(false).display().to_string(),
            "audioDir": self.video_dir(true).display().to_string(),
        });
        post_page(&self.toolbar, "videoDlg", &v.to_string(), "window.ovner && ovner.videoDlg");
        self.lookup_video(&url);
    }

    fn lookup_video(&mut self, url: &str) {
        let (p, data, req, url) = (self.proxy.clone(), data_dir().to_path_buf(), self.video_req, url.to_string());
        let lang = self.lang;
        log(&format!("telusuri video: {url}"));
        // Video yang tertangkap di halaman ini (HLS/DASH/MP4): dicoba bila yt-dlp tidak mengenali
        // halamannya (mis. detik Shorts: "Unsupported url scheme").
        let tab = self.tabs.iter().position(|t| t.url == url).unwrap_or(self.active);
        let title = self.tabs.get(tab).map(|t| t.title.clone()).unwrap_or_default();
        let cands: Vec<(String, Vec<String>)> = self
            .media_candidates(tab, "")
            .into_iter()
            .map(|m| (m.url, m.headers.iter().map(|(k, v)| format!("{k}: {v}")).collect()))
            .collect();
        self.video_alt = cands.iter().cloned().collect();
        std::thread::spawn(move || {
            let note = |what: &str| send(&p, UserEvent::VideoInfo(req, Ok(json!({"note": tf(lang, "d.video_tools", &[("t", what)])}))));
            let needs = video::Needs { ffmpeg: !cands.is_empty(), deno: video::is_youtube(&url) };
            let r = video::ensure_tools(&data, needs, &note).and_then(|_| video::probe(&data, &url));
            let usable = |v: &Value| v["choices"].as_array().is_some_and(|c| !c.is_empty());
            let r = match r {
                Ok(v) if usable(&v) || cands.is_empty() => Ok(v),
                first => {
                    let why = match &first {
                        Ok(_) => "tidak ada format".to_string(),
                        Err(e) => e.clone(),
                    };
                    log(&format!("[video] yt-dlp tidak mengenali halaman ({why}); mencoba {} video yang tertangkap di halaman", cands.len()));
                    let mut found = None;
                    for (src, headers) in &cands {
                        match video::probe_with(&data, src, headers) {
                            Ok(mut v) if usable(&v) => {
                                log(&format!("[video] stream halaman dipakai: {}", src.chars().take(200).collect::<String>()));
                                v["source"] = json!(src);
                                v["viaStream"] = json!(true);
                                if !title.trim().is_empty() {
                                    v["title"] = json!(title);
                                    v["name"] = json!(video::safe_name(&title));
                                }
                                found = Some(Ok(v));
                                break;
                            }
                            Ok(_) => {}
                            Err(e) => log(&format!("[video] stream gagal ditelusuri: {e}")),
                        }
                    }
                    found.unwrap_or(first)
                }
            };
            send(&p, UserEvent::VideoInfo(req, r));
        });
    }

    fn on_video_info(&mut self, req: u64, r: Result<Value, String>) {
        if req != self.video_req || !self.switch_to(self.video_win) {
            return;
        }
        let v = match r {
            Ok(mut v) if v.get("note").is_some() => {
                v["loading"] = json!(true);
                v
            }
            Ok(mut v) => {
                v["loading"] = json!(false);
                v["tools"] = json!([video::ytdlp(data_dir()).exists(), video::ffmpeg(data_dir()).exists()]);
                v
            }
            Err(e) => {
                log(&format!("telusuri video gagal: {e}"));
                json!({"loading": false, "error": e})
            }
        };
        post_page(&self.toolbar, "videoDlg", &v.to_string(), "window.ovner && ovner.videoDlg");
    }

    /// Mulai (atau tunda, `later`) unduhan video dari dialog.
    fn start_video_spec(&mut self, mut spec: video::Spec, later: bool) {
        let id = win::next_download_id();
        // Nama yang sudah dipakai berkas lain diberi (1), (2), ... supaya yt-dlp tidak
        // menganggapnya "sudah diunduh" lalu memakai berkas lama.
        spec.name = video::unique_name(Path::new(&spec.dir), &spec.name, &spec.key);
        let name = spec.name.clone();
        self.downloads.push(Download {
            id,
            url: spec.page.clone(),
            path: Path::new(&spec.dir).join(&name).display().to_string(),
            name,
            total: 0,
            received: 0,
            state: if later { "paused".into() } else { "progress".into() },
            time: store::now(),
            engine: false,
            speed: 0,
            conns: 0,
            video: true,
            tab: 0,
            vspec: later.then(|| spec.clone()),
            error: String::new(),
            subs_retry: None,
        });
        self.dl_bubble = true;
        if later {
            log(&format!("unduh video ditunda ({}): {}", spec.key, spec.page));
            self.save_downloads();
        } else {
            self.download_started(id);
            self.run_video(id, spec);
        }
        self.refresh_pages("downloads");
        self.last_render_key.clear();
        self.render();
    }

    /// Jalankan yt-dlp untuk unduhan video `id`.
    fn run_video(&mut self, id: u64, mut spec: video::Spec) {
        let _ = std::fs::create_dir_all(&spec.dir);
        // Unduhan yang ditunda: nama bisa sudah terpakai sejak dijadwalkan.
        let fresh = video::unique_name(Path::new(&spec.dir), &spec.name, &spec.key);
        if fresh != spec.name {
            spec.name = fresh;
            if let Some(d) = self.downloads.iter_mut().rev().find(|d| d.id == id) {
                d.path = Path::new(&spec.dir).join(&spec.name).display().to_string();
                d.name = spec.name.clone();
            }
        }
        let (p, data) = (self.proxy.clone(), data_dir().to_path_buf());
        let lang = self.lang;
        log(&format!("unduh video ({}): {}", spec.key, spec.page));
        if video::wants_subs(&spec) {
            // Subtitle diambil lewat halaman YouTube selagi videonya diunduh.
            self.start_page_subs(id, &mut spec, None);
            self.video_specs.insert(id, spec.clone());
        }
        std::thread::spawn(move || {
            let note = |what: &str| send(&p, UserEvent::Video(id, video::Event::Note(tf(lang, "d.video_tools", &[("t", what)]))));
            if let Err(e) = video::ensure_tools(&data, spec.needs(), &note) {
                send(&p, UserEvent::Video(id, video::Event::Done { ok: false, path: String::new(), error: e }));
                return;
            }
            let p2 = p.clone();
            let want_h: Option<u64> = spec.key.strip_prefix("v:").and_then(|h| h.parse().ok());
            let data2 = data.clone();
            let on_ev = move |ev: video::Event| {
                // Periksa hasil: resolusi sebenarnya dibanding pilihan (dicatat untuk laporan).
                let ev = match ev {
                    video::Event::Done { ok: true, path, error } => {
                        let mut warn = error;
                        if let Some((h, codec)) = video::probe_result(&data2, Path::new(&path)) {
                            log(&format!("hasil video: {h}p {codec}, {} MB: {path}", std::fs::metadata(&path).map(|m| m.len() / 1_048_576).unwrap_or(0)));
                            if let Some(w) = want_h.filter(|w| h * 10 < w * 9) {
                                warn = if warn.is_empty() { format!("{h}p (dipilih {w}p)") } else { format!("{h}p (dipilih {w}p) · {warn}") };
                                log(&format!("PERINGATAN: kualitas hasil {h}p lebih rendah dari pilihan {w}p"));
                            }
                        }
                        video::Event::Done { ok: true, path, error: warn }
                    }
                    ev => ev,
                };
                send(&p2, UserEvent::Video(id, ev));
            };
            match video::start(&data, &spec, on_ev) {
                Ok(job) => send(&p, UserEvent::VideoJob(id, job)),
                Err(e) => send(&p, UserEvent::Video(id, video::Event::Done { ok: false, path: String::new(), error: e })),
            }
        });
    }

    fn on_video(&mut self, id: u64, ev: video::Event) {
        let Some(d) = self.downloads.iter_mut().rev().find(|d| d.id == id) else { return };
        match ev {
            // Nama berkas sudah ditentukan di dialog (judul + ekstensi pilihan).
            video::Event::Title(t) => {
                if d.name.is_empty() {
                    d.name = t;
                }
            }
            video::Event::Note(n) => {
                self.dl_meta.entry(id).or_default().note = n;
                self.last_render_key.clear();
            }
            video::Event::Path(p) => d.path = p,
            video::Event::SubsFailed(_) => {
                d.subs_retry = self.video_specs.get(&id).cloned();
            }
            video::Event::Progress { received, total, speed, eta } => {
                self.dl_meta.entry(id).or_default().note.clear();
                d.received = received as i64;
                d.total = total as i64;
                d.speed = speed;
                self.dl_meta.entry(id).or_default().eta = eta;
            }
            video::Event::Done { ok, path, error } => {
                d.state = if ok { "done".into() } else { "failed".into() };
                d.speed = 0;
                if ok {
                    d.error = error.clone();
                    if let Ok(m) = std::fs::metadata(&path) {
                        d.received = m.len() as i64;
                        d.total = m.len() as i64;
                    }
                    d.name = Path::new(&path).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| d.name.clone());
                    d.path = path;
                } else {
                    // Sisa .part/.ytdl dan potongan format (nama.f137.mp4) dihapus.
                    if !d.path.is_empty() {
                        delete_download_files(&d.path);
                    }
                    log(&format!("unduh video gagal: {error}"));
                    d.error = error;
                    self.dl_meta.entry(id).or_default().note.clear();
                }
                self.video_jobs.remove(&id);
                self.video_specs.remove(&id);
                self.trim_after_download();
                self.save_downloads();
                self.last_render_key.clear();
                self.render();
            }
        }
        self.refresh_pages("downloads");
        if self.dl_render_at.elapsed() >= Duration::from_millis(900) {
            self.dl_render_at = Instant::now();
            self.last_render_key.clear();
            self.render();
        }
    }

    /// "Coba unduh subtitle lagi": ambil subtitle untuk video yang sudah tersimpan.
    fn retry_video_subs(&mut self, id: u64) {
        let Some(d) = self.downloads.iter_mut().rev().find(|d| d.id == id) else { return };
        let Some(spec) = d.subs_retry.clone() else { return };
        if self.dl_meta.get(&id).is_some_and(|m| m.note == "subtitle…") {
            return;
        }
        let path = PathBuf::from(&d.path);
        let mut spec = spec;
        self.dl_meta.entry(id).or_default().note = "subtitle…".into();
        log(&format!("coba unduh subtitle lagi: {}", d.name));
        // Lewat halaman YouTube dulu; hasilnya (berhasil atau tidak) lalu diteruskan ke
        // retry_subs, yang memakai yt-dlp hanya bila halaman gagal.
        if !self.start_page_subs(id, &mut spec, Some(path.clone())) {
            let (p, data) = (self.proxy.clone(), data_dir().to_path_buf());
            std::thread::spawn(move || {
                let r = video::retry_subs(&data, &spec, &path);
                send(&p, UserEvent::VideoSubs(id, r));
            });
        }
        self.last_render_key.clear();
        self.render();
        self.refresh_pages("downloads");
    }

    /// "Ambil subtitle (.srt) dari video": semua trek teks di dalam video jadi .srt di sampingnya.
    fn extract_video_subs(&mut self, video: PathBuf, dl: u64) {
        log(&format!("ambil subtitle dari video: {}", video.display()));
        if dl != 0 {
            self.dl_meta.entry(dl).or_default().note = "subtitle…".into();
            self.refresh_pages("downloads");
            self.last_render_key.clear();
            self.render();
        }
        let (p, data) = (self.proxy.clone(), data_dir().to_path_buf());
        std::thread::spawn(move || {
            let r = video::ensure_ffmpeg(&data).and_then(|_| video::extract_subs(&data, &video)).map(|(made, skipped)| {
                let mut m = made.iter().filter_map(|p| p.file_name()).map(|n| n.to_string_lossy().to_string()).collect::<Vec<_>>().join(", ");
                if !skipped.is_empty() {
                    m.push_str(&format!(" (dilewati: {})", skipped.join("; ")));
                }
                m
            });
            send(&p, UserEvent::SubsExtracted(dl, video, r));
        });
    }

    fn on_subs_extracted(&mut self, dl: u64, video: &Path, r: Result<String, String>) {
        match &r {
            Ok(m) => log(&format!("subtitle diambil dari video: {m}")),
            Err(e) => log(&format!("ambil subtitle dari video gagal: {e}")),
        }
        if dl != 0 {
            if let Some(m) = self.dl_meta.get_mut(&dl) {
                m.note.clear();
            }
            if let Some(d) = self.downloads.iter_mut().find(|d| d.id == dl) {
                d.error = match &r {
                    Ok(m) => format!("subtitle disimpan: {m}"),
                    Err(e) => format!("ambil subtitle: {e}"),
                };
            }
            self.save_downloads();
            self.refresh_pages("downloads");
            self.last_render_key.clear();
            self.render();
        }
        match r {
            Ok(m) => {
                if dl == 0 {
                    win::info(&format!("{}\n\n{m}", t(self.lang, "p.sub_extract_ok")));
                }
                let first = m.split(", ").next().unwrap_or("").split(" (dilewati").next().unwrap_or("").to_string();
                if let Some(dir) = video.parent() {
                    win::open_path(&dir.join(first).display().to_string(), true);
                }
            }
            Err(e) if dl == 0 => win::info(&format!("{}\n\n{e}", t(self.lang, "p.sub_extract_fail"))),
            Err(_) => {}
        }
    }

    /// Satu baris pengukuran (tiap menit): RAM/commit/CPU per jenis proses, RAM Windows, tab,
    /// unduhan, sisa disk, penghitung harian. Lihat metrics.rs.
    /// RAM per jenis proses (jumlah, private working set, komit, CPU). Renderer milik toolbar
    /// dan tab vertikal Ovner dipisah sebagai "toolbar" supaya biaya tampilan Ovner terlihat.
    fn ram_by_kind(&self) -> std::collections::BTreeMap<String, (u32, u64, u64, f64)> {
        let mut kinds: std::collections::BTreeMap<String, (u32, u64, u64, f64)> = std::collections::BTreeMap::new();
        for p in &self.stats {
            let k = if p.kind == "renderer" && self.ui_pids.contains(&p.pid) { "toolbar".to_string() } else { p.kind.clone() };
            let e = kinds.entry(k).or_default();
            e.0 += 1;
            e.1 += p.working;
            e.2 += p.commit;
            e.3 += p.cpu;
        }
        kinds
    }

    /// Rincian RAM satu baris: "ovner 20 (heap Rust 9) · inti 52 · gpu 15 · toolbar 30 · tab 3×40 …".
    fn ram_breakdown(&self) -> String {
        let mb = |b: u64| b / 1_048_576;
        let k = self.ram_by_kind();
        let mut parts = Vec::new();
        for (key, label) in [("ovner", "ovner.exe"), ("browser", "inti"), ("gpu", "gpu"), ("toolbar", "toolbar"), ("renderer", "tab"), ("network", "jaringan"), ("audio", "audio"), ("storage", "penyimpanan"), ("utility", "utilitas"), ("crashpad", "crashpad")] {
            if let Some((n, w, c, _)) = k.get(key) {
                let extra = if key == "ovner" { format!(" (komit {}, heap Rust {})", mb(*c), mb(heap::now())) } else { String::new() };
                parts.push(if *n > 1 { format!("{label} {n}×{} = {}{extra}", mb(*w) / *n as u64, mb(*w)) } else { format!("{label} {}{extra}", mb(*w)) });
            }
        }
        for (key, (n, w, _, _)) in &k {
            if !["ovner", "browser", "gpu", "toolbar", "renderer", "network", "audio", "storage", "utility", "crashpad"].contains(&key.as_str()) {
                parts.push(format!("{key} {n}× {}", mb(*w)));
            }
        }
        parts.join(" · ")
    }

    fn write_metrics(&mut self) {
        if self.stats.is_empty() || self.stats_at.elapsed() > Duration::from_secs(10) {
            self.stats = self.sampler.sample(false);
            self.stats_at = Instant::now();
        }
        let mb = |b: u64| b / 1_048_576;
        let per: serde_json::Map<String, Value> = self.ram_by_kind().into_iter().map(|(k, (n, w, c, cpu))| (k, json!({"n": n, "mb": mb(w), "commit": mb(c), "cpu": (cpu * 10.0).round() / 10.0}))).collect();
        // Pemantau kebocoran: tiap jam, tren 3 jam terakhir dengan tab hidup tetap.
        {
            let live = self.all_tabs().filter(|t| t.webview.is_some()).count() as u64;
            let commit = |k: &str| per.get(k).and_then(|v| v["commit"].as_f64()).unwrap_or(0.0);
            let smp = metrics::Sample { min: self.started.elapsed().as_secs_f64() / 60.0, live, heap: Some(heap::now() as f64 / 1_048_576.0), ovner: commit("ovner"), browser: commit("browser"), toolbar: per.get("toolbar").and_then(|v| v["commit"].as_f64()) };
            self.ram_watch.push_back(smp);
            while self.ram_watch.len() > 180 {
                self.ram_watch.pop_front();
            }
            if self.ram_watch.len() % 60 == 0 && self.leak_warned.is_none_or(|t| t.elapsed() > Duration::from_secs(3 * 3600)) {
                let v: Vec<metrics::Sample> = self.ram_watch.iter().copied().collect();
                let mut tr = metrics::trends(&v, metrics::MIN_SPAN_MIN);
                tr.extend(metrics::drifts(&v));
                if let Some(w) = tr.iter().filter_map(metrics::verdict).last() {
                    self.leak_warned = Some(Instant::now());
                    log(&format!("[ram] PERINGATAN: kemungkinan kebocoran RAM: {w}. Kirim Paket diagnostik supaya bisa diperiksa."));
                }
            }
        }
        let t = usage::total(&self.stats);
        let (wt, wa) = win::mem_status().unwrap_or((0, 0));
        let dl_dir = download_dir_of(&self.settings.borrow());
        let tabs: Vec<&Tab> = self.all_tabs().collect();
        let line = json!({
            "menit": self.started.elapsed().as_secs() / 60,
            "ram": mb(t.working),
            "commit": mb(self.stats.iter().map(|p| p.commit).sum()),
            "cpu": (t.cpu * 10.0).round() / 10.0,
            "gpu": (t.gpu * 10.0).round() / 10.0,
            "gpu_mem": mb(t.gpu_mem),
            "proses": t.procs,
            "per_jenis": per,
            "heap_rust": mb(heap::now()),
            "heap_rust_puncak": mb(heap::peak()),
            "win_ram": mb(wt),
            "win_sisa": mb(wa),
            "tab": tabs.len(),
            "tab_hidup": tabs.iter().filter(|t| t.webview.is_some()).count(),
            "tab_beku": tabs.iter().filter(|t| t.suspended).count(),
            "jendela": self.window_count(),
            "tray": self.in_tray,
            "diam_dtk": win::idle_secs(),
            "unduhan_aktif": self.downloads.iter().filter(|d| d.state == "progress").count(),
            "disk_sisa_mb": win::disk_free(&dl_dir).map(mb),
        });
        metrics::write(data_dir(), line);
    }

    /// Tab YouTube yang sedang memutar: baca codec, resolusi, dan frame hilang dari pemutar
    /// (getStatsForNerds + getVideoPlaybackQuality), untuk membuktikan fitur codec di log.
    fn probe_youtube(&mut self) {
        const JS: &str = r#"(function(){try{var p=document.getElementById("movie_player"),v=document.querySelector("video");if(!p||!v||v.paused)return null;var s=p.getStatsForNerds?p.getStatsForNerds():{},q=v.getVideoPlaybackQuality?v.getVideoPlaybackQuality():{},d=p.getVideoData?p.getVideoData():{};return JSON.stringify({id:d.video_id||"",codecs:s.codecs||"",res:s.resolution||"",w:v.videoWidth,h:v.videoHeight,dropped:q.droppedVideoFrames||0,total:q.totalVideoFrames||0,quality:p.getPlaybackQuality?p.getPlaybackQuality():""});}catch(e){return null;}})()"#;
        let ids: HashSet<u64> = self.all_tabs().map(|t| t.id).collect();
        self.yt_seen.retain(|id, _| ids.contains(id));
        let targets: Vec<(u64, &WebView)> = self.all_tabs().filter(|t| video::is_youtube(&t.url)).filter_map(|t| t.webview.as_ref().filter(|w| playing_audio(w)).map(|w| (t.id, w))).collect();
        for (id, wv) in targets {
            let p = self.proxy.clone();
            let _ = wv.evaluate_script_with_callback(JS, move |r| send(&p, UserEvent::YtStats(id, r)));
        }
    }

    fn on_yt_stats(&mut self, tab: u64, r: &str) {
        let v: Value = serde_json::from_str(r).ok().and_then(|o: Value| o.as_str().and_then(|s| serde_json::from_str(s).ok())).unwrap_or(Value::Null);
        if v.is_null() {
            return;
        }
        let key = format!("{}|{}|{}", v["id"].as_str().unwrap_or(""), v["codecs"].as_str().unwrap_or(""), v["res"].as_str().unwrap_or(""));
        // Dicatat bila video/codec/resolusi berubah, atau tiap 10 menit selagi diputar.
        let due = self.yt_seen.get(&tab).is_none_or(|(k, at)| *k != key || at.elapsed() >= Duration::from_secs(600));
        if !due {
            return;
        }
        self.yt_seen.insert(tab, (key, Instant::now()));
        let (dropped, total) = (v["dropped"].as_u64().unwrap_or(0), v["total"].as_u64().unwrap_or(0));
        log(&format!(
            "[codec] YouTube {}: {} · {}x{} ({}) · frame hilang {dropped}/{total} ({:.2}%) · mode codec {}",
            v["id"].as_str().unwrap_or("?"),
            v["codecs"].as_str().unwrap_or("?"),
            v["w"],
            v["h"],
            v["quality"].as_str().unwrap_or(""),
            if total > 0 { dropped as f64 * 100.0 / total as f64 } else { 0.0 },
            self.settings.borrow().yt_codec
        ));
    }

    /// Mulai mengambil subtitle unduhan `dl` lewat halaman YouTube: di tab yang sedang memutar
    /// video itu, atau di tab sementara di belakang (suara dimatikan, ditutup lagi). Mengisi
    /// `spec.page_srt`. false = bukan video YouTube / tab tidak bisa dibuka.
    fn start_page_subs(&mut self, dl: u64, spec: &mut video::Spec, retry: Option<PathBuf>) -> bool {
        if !video::wants_subs(spec) || !self.settings.borrow().video_subs_page {
            return false;
        }
        let Some(vid) = video::youtube_id(&spec.page) else { return false };
        let dir = data_dir().join("tmp");
        let _ = std::fs::create_dir_all(&dir);
        let nonce = format!("{dl}{:x}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0));
        let path = dir.join(format!("subs-{nonce}.srt"));
        let _ = std::fs::remove_file(&path);
        let live = self
            .all_tabs()
            .filter(|t| !t.private)
            .find(|t| t.webview.as_ref().and_then(|w| w.url().ok()).and_then(|u| video::youtube_id(&u)).as_deref() == Some(vid.as_str()))
            .map(|t| t.id);
        let (tab, temp) = match live {
            Some(t) => (t, false),
            None => {
                let before: HashSet<u64> = self.tabs.iter().map(|t| t.id).collect();
                self.open_tab(&format!("https://www.youtube.com/watch?v={vid}"), false, false);
                match self.tabs.iter().find(|t| !before.contains(&t.id)) {
                    Some(t) => (t.id, true),
                    None => return false,
                }
            }
        };
        spec.page_srt = path.display().to_string();
        let lang = spec.sub.split(',').next().unwrap_or("").trim().to_string();
        log(&format!("subtitle {lang} diambil lewat halaman YouTube ({}): {vid}", if temp { "tab sementara" } else { "tab yang terbuka" }));
        self.page_subs.insert(
            dl,
            PageSubs { tab, nonce, vid, lang, auto: spec.sub_auto, path, polls: 0, max: if temp { 80 } else { 50 }, temp, retry: retry.map(|v| (spec.clone(), v)) },
        );
        self.poll_page_subs(dl);
        true
    }

    fn poll_page_subs(&mut self, dl: u64) {
        let Some(ps) = self.page_subs.get_mut(&dl) else { return };
        ps.polls += 1;
        if ps.polls > ps.max {
            self.finish_page_subs(dl, Err("halaman YouTube tidak menjawab".into()));
            return;
        }
        let js = video::page_subs_js(&ps.nonce, &ps.vid, &ps.lang, ps.auto, ps.temp);
        let tab = ps.tab;
        let p = self.proxy.clone();
        let sent = self
            .all_tabs()
            .find(|t| t.id == tab)
            .and_then(|t| t.webview.as_ref())
            .is_some_and(|wv| wv.evaluate_script_with_callback(&js, move |r| send(&p, UserEvent::PageSubs(dl, r))).is_ok());
        if !sent {
            self.finish_page_subs(dl, Err("tab YouTube ditutup atau ditidurkan".into()));
        }
    }

    fn on_page_subs(&mut self, dl: u64, r: &str) {
        if !self.page_subs.contains_key(&dl) {
            return;
        }
        let outer: Value = serde_json::from_str(r).unwrap_or(Value::Null);
        let v: Value = match outer.as_str() {
            Some("wait") | None => Value::Null,
            Some(s) => serde_json::from_str(s).unwrap_or(Value::Null),
        };
        match v["state"].as_str() {
            Some("ok") => {
                let res = video::json3_to_srt(v["json"].as_str().unwrap_or("")).and_then(|srt| {
                    let path = self.page_subs.get(&dl).map(|p| p.path.clone()).unwrap_or_default();
                    let tmp = path.with_extension("part");
                    std::fs::write(&tmp, &srt).and_then(|_| std::fs::rename(&tmp, &path)).map_err(|e| format!("tidak bisa menulis subtitle: {e}"))?;
                    Ok(format!(
                        "{} baris, bahasa {}{}, lewat {}",
                        srt.matches(" --> ").count(),
                        v["lang"].as_str().unwrap_or(""),
                        if v["kind"] == "asr" { " (otomatis)" } else { "" },
                        v["via"].as_str().unwrap_or("")
                    ))
                });
                self.finish_page_subs(dl, res);
            }
            Some("fail") => self.finish_page_subs(dl, Err(v["error"].as_str().unwrap_or("gagal").to_string())),
            // Pemutar belum siap / masih mengambil: periksa lagi sebentar lagi.
            _ => {
                let p = self.proxy.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(500));
                    send(&p, UserEvent::PageSubsPoll(dl));
                });
            }
        }
    }

    fn finish_page_subs(&mut self, dl: u64, r: Result<String, String>) {
        let Some(ps) = self.page_subs.remove(&dl) else { return };
        match &r {
            Ok(m) => log(&format!("subtitle lewat halaman YouTube berhasil: {m}")),
            Err(e) => {
                log(&format!("subtitle lewat halaman YouTube gagal: {e}"));
                // Tanda untuk langkah subtitle di belakang: berhenti menunggu, pakai yt-dlp.
                let _ = std::fs::write(format!("{}.fail", ps.path.display()), e);
            }
        }
        if ps.temp {
            let tab = ps.tab;
            self.each_window(|a| {
                if let Some(j) = a.tab_index(tab) {
                    a.close_tab(j);
                }
            });
        }
        if let Some((spec, video)) = ps.retry {
            let (p, data) = (self.proxy.clone(), data_dir().to_path_buf());
            std::thread::spawn(move || {
                let r = video::retry_subs(&data, &spec, &video);
                send(&p, UserEvent::VideoSubs(dl, r));
            });
        }
    }

    fn on_video_subs(&mut self, id: u64, r: Result<String, String>) {
        self.dl_meta.entry(id).or_default().note.clear();
        if let Some(d) = self.downloads.iter_mut().rev().find(|d| d.id == id) {
            match r {
                Ok(m) => {
                    log(&format!("subtitle berhasil: {m}"));
                    d.subs_retry = None;
                    d.error.clear();
                    if let Ok(meta) = std::fs::metadata(&d.path) {
                        d.received = meta.len() as i64;
                        d.total = meta.len() as i64;
                    }
                }
                Err(e) => {
                    log(&format!("subtitle masih gagal: {e}"));
                    d.error = format!("subtitle gagal: {e}");
                }
            }
        }
        self.save_downloads();
        self.last_render_key.clear();
        self.render();
        self.refresh_pages("downloads");
    }

    /// Jawaban uji server: ambil alih dengan mesin unduh Ovner, atau biarkan WebView2.
    fn on_dl_probe(&mut self, id: u64, tab: u64, req: dlengine::Request, path: String, res: Result<u64, String>) {
        if self.dl_cancelled.remove(&id) {
            return;
        }
        let total = match res {
            Ok(t) => {
                // Ukuran dari server harus sama dengan yang dilaporkan halaman. Beda berarti
                // alamat itu dilayani skrip situs (service worker: Telegram/WhatsApp Web) atau
                // butuh sesi halaman: biarkan WebView2 yang mengunduh.
                let expected = self.downloads.iter().rev().find(|d| d.id == id).map(|d| d.total).unwrap_or(0);
                if expected > 0 && expected as u64 != t {
                    log(&format!("[unduh] unduhan biasa (WebView2): ukuran dari server {} B berbeda dengan halaman {} B", t, expected));
                    win::resolve_download(id, false);
                    return;
                }
                let m = self.dl_meta.entry(id).or_default();
                m.resumable = Some(true);
                // Mirror berbeda dari alamat asal: cari lokasi server mirror itu.
                if host_of(&req.url) != self.downloads.iter().rev().find(|d| d.id == id).and_then(|d| host_of(&d.url)) {
                    m.lookup_url = req.url.clone();
                    m.server = Value::Null;
                }
                t
            }
            Err(e) => {
                if e.contains("tidak mendukung") {
                    self.dl_meta.entry(id).or_default().resumable = Some(false);
                }
                log(&format!("unduhan biasa (WebView2): {e}"));
                win::resolve_download(id, false);
                return;
            }
        };
        let conns = self.settings.borrow().dl_connections as usize;
        // free_download_path, bukan dlengine::unique_path: yang terakhir hanya melihat berkas akhir,
        // sehingga dua unduhan bernama sama yang berjalan bersamaan mendapat `.ovnerpart` yang sama
        // dan yang kedua mengosongkannya (truncate) di tengah unduhan pertama.
        let target = free_download_path(Path::new(&path));
        let p = self.proxy.clone();
        match dlengine::start(req.clone(), &target, total, conns, move |u| send(&p, UserEvent::DlUpdate(id, u))) {
            Ok(job) => {
                win::resolve_download(id, true);
                self.close_finished_popup(tab);
                log(&format!("mesin unduh Ovner: {} ({} MB, {conns} koneksi)", req.url, total / 1_048_576));
                let name = target.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| req.url.clone());
                self.dl_meta.entry(id).or_default().connecting = false;
                match self.downloads.iter_mut().rev().find(|d| d.id == id) {
                    Some(d) => {
                        d.path = target.display().to_string();
                        d.name = name;
                        d.total = total as i64;
                        d.engine = true;
                    }
                    None => self.downloads.push(Download {
                        id,
                        url: req.url.clone(),
                        path: target.display().to_string(),
                        name,
                        total: total as i64,
                        received: 0,
                        state: "progress".into(),
                        time: store::now(),
                        engine: true,
                        speed: 0,
                        conns: 0,
                        video: false,
                        vspec: None,
                        error: String::new(),
                        subs_retry: None,
                        tab: 0,
                    }),
                }
                self.dl_jobs.insert(id, (job, tab));
                self.download_started(id);
                self.dl_bubble = true;
                self.refresh_pages("downloads");
                self.last_render_key.clear();
                self.render();
            }
            Err(e) => {
                log(&format!("mesin unduh Ovner tidak bisa mulai ({e}); unduhan biasa"));
                win::resolve_download(id, false);
            }
        }
    }

    fn on_dl_update(&mut self, id: u64, u: dlengine::Update) {
        let u_kind = if matches!(u, dlengine::Update::Progress { .. }) { "progress" } else { "done" };
        let Some(d) = self.downloads.iter_mut().rev().find(|d| d.id == id) else { return };
        match u {
            dlengine::Update::Progress { received, total, speed, conns, paused } => {
                d.received = received as i64;
                d.total = total as i64;
                d.speed = speed;
                d.conns = conns;
                d.state = if paused { "paused".into() } else { "progress".into() };
            }
            dlengine::Update::Done { ok, path, received, error } => {
                d.state = if ok { "done".into() } else { "failed".into() };
                d.received = received as i64;
                d.speed = 0;
                d.conns = 0;
                if ok {
                    d.name = Path::new(&path).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| d.name.clone());
                    d.path = path;
                }
                let (url, err) = (d.url.clone(), error.unwrap_or_default());
                let job = self.dl_jobs.remove(&id);
                if err == "dibatalkan" {
                    // Pegangan berkas dilepas bersama job; pastikan sisa .ovnerpart hilang.
                    drop(job);
                    delete_download_files(&d.path);
                    self.trim_after_download();
                    self.save_downloads();
                    self.last_render_key.clear();
                    self.render();
                    self.refresh_pages("downloads");
                    return;
                }
                if !ok && err != "dibatalkan" && received > 1_048_576 {
                    // Sudah berjalan jauh: jangan mulai ulang dari nol lewat WebView2.
                    log(&format!("mesin unduh Ovner gagal setelah {} MB: {err}", received / 1_048_576));
                } else if !ok && err != "dibatalkan" {
                    // Gagal sejak awal (mis. tautan sekali pakai): ulangi lewat WebView2.
                    log(&format!("mesin unduh Ovner gagal: {err}; diulang dengan WebView2"));
                    self.dl_skip.borrow_mut().insert(url.clone());
                    let tab = job.map(|j| j.1).and_then(|t| self.tab_index(t)).filter(|&i| self.tabs[i].webview.is_some()).unwrap_or(self.active);
                    if let Some(wv) = self.tabs.get(tab).and_then(|t| t.webview.as_ref()) {
                        let _ = wv.load_url(&url);
                    }
                }
                self.trim_after_download();
                self.save_downloads();
                self.last_render_key.clear();
                self.render();
            }
        }
        // Halaman Unduhan paling sering tiap detik (dulu 4× per detik).
        if self.dl_page_at.elapsed() >= Duration::from_millis(950) || !matches!(u_kind, "progress") {
            self.dl_page_at = Instant::now();
            self.refresh_pages("downloads");
        }
        // Gelembung toolbar diperbarui paling sering tiap detik.
        if self.dl_render_at.elapsed() >= Duration::from_millis(900) {
            self.dl_render_at = Instant::now();
            self.last_render_key.clear();
            self.render();
        }
    }

    /// Pasangkan pemeriksaan berkas program/arsip dengan baris unduhannya (lewat jalur berkas;
    /// bila jalurnya berbeda, setelah 3 detik dipakai unduhan WebView2 terbaru dari tab yang
    /// sama), lalu tampilkan Simpan/Buang.
    fn apply_pending_confirms(&mut self) {
        if self.pending_confirms.is_empty() {
            return;
        }
        let norm = |p: &str| p.replace('/', "\\").to_lowercase();
        let mut changed = false;
        let list = std::mem::take(&mut self.pending_confirms);
        for (check, tab, path, ext, origin, at) in list {
            let free = |d: &Download, meta: &HashMap<u64, DlMeta>| d.state == "progress" && !d.engine && !meta.get(&d.id).is_some_and(|m| m.confirm.is_some());
            let mut hit = self.downloads.iter().rev().find(|d| free(d, &self.dl_meta) && norm(&d.path) == norm(&path)).map(|d| d.id);
            if hit.is_none() && at.elapsed() >= Duration::from_secs(3) {
                hit = self.downloads.iter().rev().find(|d| free(d, &self.dl_meta) && d.tab == tab).map(|d| d.id);
            }
            match hit {
                Some(id) => {
                    let host = host_of(&origin).unwrap_or(origin.clone());
                    let m = self.dl_meta.entry(id).or_default();
                    m.confirm = Some(check);
                    m.note = format!("Berkas program/arsip ({ext}) dari {host}: Simpan atau Buang?");
                    changed = true;
                }
                // Belum ada barisnya: coba lagi nanti (maks. 1 menit, lalu biarkan WebView2).
                None if at.elapsed() < Duration::from_secs(60) => self.pending_confirms.push((check, tab, path, ext, origin, at)),
                None => {
                    win::resolve_save_check(check, true);
                    log(&format!("[unduh] PERINGATAN: berkas program/arsip ({ext}) tidak ketemu di daftar unduhan, disimpan tanpa konfirmasi: {path}"));
                }
            }
        }
        if changed {
            self.dl_bubble = true;
            self.refresh_pages("downloads");
            self.last_render_key.clear();
            self.render();
        }
    }

    /// Unduhan WebView2 dari server yang 0 byte selama `RESCUE_AFTER` (terlihat di unduhan dari
    /// pop-up Gemini: mulai, lalu diam selamanya) diambil alih koneksi Ovner sendiri dengan cookie
    /// halaman, seperti mesin unduh.
    fn rescue_stalled(&mut self) {
        let due: Vec<(u64, u64, String)> = self
            .downloads
            .iter()
            .filter(|d| {
                d.state == "progress"
                    && !d.engine
                    && !d.video
                    && d.received <= 0
                    && (d.url.starts_with("https://") || d.url.starts_with("http://"))
                    && !engine_unsafe_host(&d.url)
                    && !self.dl_rescue.contains_key(&d.id)
                    && !self.rescue_finish.contains_key(&d.id)
                    && !self.dl_jobs.contains_key(&d.id)
                    && self.dl_meta.get(&d.id).is_some_and(|m| {
                        // Unduhan dari pop-up (Gemini) dibantu lebih cepat: di sana WebView2 paling
                        // sering diam.
                        let from_popup = self.tab_index(d.tab).is_some_and(|i| self.tabs[i].popup) || self.tab_index(d.tab).is_none();
                        let wait = if from_popup { RESCUE_AFTER_POPUP } else { RESCUE_AFTER };
                        !m.pdf && m.confirm.is_none() && !m.connecting && m.started.is_some_and(|t| t.elapsed() >= wait)
                    })
            })
            .map(|d| (d.id, d.tab, d.url.clone()))
            .collect();
        for (id, tab, url) in due {
            let wv = self
                .tab_index(tab)
                .and_then(|i| self.tabs[i].webview.as_ref())
                .or_else(|| self.tabs.get(self.active).and_then(|t| t.webview.as_ref()))
                .or_else(|| self.tabs.iter().find_map(|t| t.webview.as_ref()));
            let Some(wv) = wv else { continue };
            self.dl_rescue.insert(id, Arc::new(std::sync::atomic::AtomicBool::new(false)));
            let p = self.proxy.clone();
            win::get_cookies(wv, &url, move |c| send(&p, UserEvent::DlRescue(id, c)));
        }
    }

    fn rescue_start(&mut self, id: u64, cookie: String) {
        let Some(flag) = self.dl_rescue.get(&id).cloned() else { return };
        let Some(pos) = self.downloads.iter().rposition(|d| d.id == id) else { return };
        if self.downloads[pos].state != "progress" || self.downloads[pos].received > 0 {
            // Sementara itu WebView2 mulai menerima data: biarkan.
            self.dl_rescue.remove(&id);
            return;
        }
        let (tab, url, path, name) = {
            let d = &self.downloads[pos];
            (d.tab, d.url.clone(), d.path.clone(), d.name.clone())
        };
        let (ua, referer) = self
            .tab_index(tab)
            .map(|i| (self.tabs[i].webview.as_ref().map(win::user_agent).unwrap_or_default(), self.tabs[i].page.borrow().clone()))
            .unwrap_or_else(|| (self.tabs.iter().find_map(|t| t.webview.as_ref()).map(win::user_agent).unwrap_or_default(), String::new()));
        let mut headers = Vec::new();
        if !cookie.is_empty() {
            headers.push(("Cookie".to_string(), cookie));
        }
        if referer.starts_with("http") {
            headers.push(("Referer".to_string(), referer));
        }
        let req = dlengine::Request { url: url.clone(), user_agent: ua, headers, if_range: None, wait_secs: 0 };
        let waited = self.dl_meta.get(&id).and_then(|m| m.started).map(|t| t.elapsed().as_secs_f32()).unwrap_or(0.0);
        log(&format!("[unduh] WebView2 belum menerima data setelah {waited:.1} detik: koneksi cadangan Ovner ikut mengunduh {name}"));
        // Ditulis ke berkas sementara di sebelah tujuan; dipindah ke nama aslinya setelah unduhan
        // WebView2 dibatalkan (WebView2 sudah membuat berkas 0 byte bernama sama).
        let final_path = if path.is_empty() { download_dir_of(&self.settings.borrow()).join(&name) } else { PathBuf::from(&path) };
        let part = PathBuf::from(format!("{}.ovnerpart", final_path.display()));
        let p = self.proxy.clone();
        std::thread::spawn(move || {
            let p2 = p.clone();
            let r = dlengine::fetch_whole(&req, &part, false, &flag, move |g| send(&p2, UserEvent::DlRescueProgress(id, g)));
            if r.is_err() {
                let _ = std::fs::remove_file(&part);
            }
            send(&p, UserEvent::DlRescueDone(id, r.map(|n| (n, part.display().to_string()))));
        });
    }

    /// Koneksi cadangan selesai. Berhasil dan WebView2 belum: batalkan unduhan WebView2, lalu
    /// pindahkan berkas ke nama aslinya (setelah WebView2 melepas berkasnya, lihat
    /// `finish_rescue`). WebView2 sudah selesai duluan: buang hasil cadangan.
    fn rescue_done(&mut self, id: u64, r: Result<(u64, String), String>) {
        self.dl_rescue.remove(&id);
        let Some(pos) = self.downloads.iter().rposition(|d| d.id == id) else { return };
        if self.downloads[pos].state != "progress" {
            if let Ok((_, part)) = r {
                let _ = std::fs::remove_file(part);
            }
            return;
        }
        match r {
            Ok((n, part)) => {
                let tab = self.downloads[pos].tab;
                self.dl_forced.insert(id);
                win::cancel_download(id);
                if let Some(i) = self.tab_index(tab) {
                    self.tabs[i].downloads_live = self.tabs[i].downloads_live.saturating_sub(1);
                }
                self.rescue_finish.insert(id, (PathBuf::from(part), n, Instant::now()));
                self.close_finished_popup(tab);
            }
            Err(e) => {
                if self.dl_meta.get(&id).is_some_and(|m| m.user_cancel) {
                    let d = &mut self.downloads[pos];
                    d.state = "failed".into();
                    d.speed = 0;
                    win::cancel_download(id);
                    self.dl_forced.insert(id);
                    self.save_downloads();
                } else {
                    log(&format!("[unduh] PERINGATAN: koneksi cadangan Ovner gagal ({e}), menunggu WebView2: {}", self.downloads[pos].name));
                }
            }
        }
        self.refresh_pages("downloads");
        self.last_render_key.clear();
        self.render();
    }

    /// Pindahkan hasil koneksi cadangan ke nama aslinya. Dipanggil saat WebView2 melaporkan
    /// unduhannya dibatalkan, atau paling lambat 3 detik kemudian.
    fn finish_rescue(&mut self, id: u64) {
        let Some((part, n, _)) = self.rescue_finish.remove(&id) else { return };
        let final_path = PathBuf::from(part.display().to_string().trim_end_matches(".ovnerpart"));
        // Sisa berkas 0 byte dari WebView2 dibuang supaya nama aslinya bisa dipakai (dulu "(1)").
        if std::fs::metadata(&final_path).is_ok_and(|m| m.len() == 0) {
            let _ = std::fs::remove_file(&final_path);
        }
        let target = if final_path.exists() { dlengine::unique_path(&final_path) } else { final_path };
        let ok = std::fs::rename(&part, &target).is_ok();
        if let Some(d) = self.downloads.iter_mut().rev().find(|d| d.id == id) {
            if ok {
                d.state = "done".into();
                d.received = n as i64;
                if d.total <= 0 {
                    d.total = n as i64;
                }
                d.engine = true;
                d.conns = 1;
                d.name = target.file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_else(|| d.name.clone());
                d.path = target.display().to_string();
            } else {
                d.state = "failed".into();
                d.error = "berkas hasil tidak bisa dipindah".into();
            }
            d.speed = 0;
        }
        self.trim_after_download();
        self.save_downloads();
        self.update_priority();
        self.refresh_pages("downloads");
        self.last_render_key.clear();
        self.render();
    }

    fn download_action(&mut self, kind: &str, id: u64) {
        let Some(pos) = self.downloads.iter().position(|d| d.id == id) else { return };
        let path = self.downloads[pos].path.clone();
        // Video yang ditunda ("Nanti"): lanjutkan = mulai sekarang, batalkan = hapus dari antrean.
        if self.downloads[pos].vspec.is_some() && matches!(kind, "dl-resume" | "dl-cancel") {
            let spec = self.downloads[pos].vspec.take();
            if kind == "dl-resume" {
                self.downloads[pos].state = "progress".into();
                self.download_started(id);
                if let Some(spec) = spec {
                    self.run_video(id, spec);
                }
            } else {
                self.downloads[pos].state = "failed".into();
            }
            self.save_downloads();
            self.refresh_pages("downloads");
            self.last_render_key.clear();
            self.render();
            return;
        }
        match kind {
            "dl-open" if Path::new(&path).exists() => win::open_path(&path, false),
            "dl-show" if Path::new(&path).exists() => win::open_path(&path, true),
            "video-sub-retry" => self.retry_video_subs(id),
            "video-sub-extract" if Path::new(&path).exists() => self.extract_video_subs(PathBuf::from(&path), id),
            "dl-keep" | "dl-discard" => {
                let keep = kind == "dl-keep";
                if let Some(check) = self.dl_meta.get_mut(&id).and_then(|m| m.confirm.take()) {
                    win::resolve_save_check(check, keep);
                    let name = self.downloads[pos].name.clone();
                    log(&format!("[unduh] berkas program/arsip {}: {name}", if keep { "disimpan atas izin pengguna" } else { "dibuang pengguna" }));
                    if let Some(m) = self.dl_meta.get_mut(&id) {
                        m.note.clear();
                        if !keep {
                            m.user_cancel = true;
                        }
                    }
                }
                self.refresh_pages("downloads");
                self.last_render_key.clear();
                self.render();
            }
            "dl-cancel" if self.dl_rescue.contains_key(&id) => {
                // Sedang diambil alih koneksi Ovner: hentikan koneksinya.
                if let Some(f) = self.dl_rescue.get(&id) {
                    f.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                self.dl_meta.entry(id).or_default().user_cancel = true;
            }
            "dl-cancel" if self.dl_meta.get(&id).is_some_and(|m| m.confirm.is_some()) => {
                // Masih menunggu Simpan/Buang: batal = buang.
                self.download_action("dl-discard", id);
            }
            "dl-cancel" => match (self.dl_jobs.get(&id), self.video_jobs.get(&id)) {
                (Some((job, _)), _) => job.cancel(),
                (_, Some(v)) => v.cancel(),
                _ if self.dl_meta.get(&id).is_some_and(|m| m.pdf) && self.downloads[pos].state == "progress" => {
                    // PDF: hentikan pembacaan respons dan koneksi kedua.
                    if let Some(m) = self.dl_meta.get_mut(&id) {
                        m.user_cancel = true;
                    }
                    if let Some(r) = self.pdf_race.get_mut(&id) {
                        r.cancel.store(true, std::sync::atomic::Ordering::SeqCst);
                        r.finished = true;
                    }
                    if !win::cancel_download(id) {
                        // Pembacaan respons sudah berhenti: tandai batal di sini.
                        let d = &mut self.downloads[pos];
                        d.state = "failed".into();
                        d.speed = 0;
                        self.save_downloads();
                        self.refresh_pages("downloads");
                        self.update_priority();
                    }
                }
                _ if self.dl_meta.get(&id).is_some_and(|m| m.connecting) => {
                    // Masih menguji server: batalkan unduhan WebView2 yang ditahan dan jangan
                    // mulai mesin unduh saat hasil uji datang (dulu tetap lanjut sampai selesai).
                    self.dl_cancelled.insert(id);
                    win::resolve_download(id, true);
                    // Masih menunggu server (halaman mirip unduhan): batalkan permintaannya.
                    win::cancel_download(id);
                    self.dl_waiting.remove(&id);
                    if let Some(m) = self.dl_meta.get_mut(&id) {
                        m.connecting = false;
                    }
                    let d = &mut self.downloads[pos];
                    d.state = "failed".into();
                    d.speed = 0;
                    self.save_downloads();
                    self.refresh_pages("downloads");
                }
                _ => {
                    let stream = win::is_pdf_stream(id);
                    self.dl_meta.entry(id).or_default().user_cancel = true;
                    win::cancel_download(id);
                    // Unduhan WebView2 yang macet (mis. 0 KB) kadang tidak menanggapi Cancel:
                    // tetap tandai batal di Ovner, supaya tidak "calculating…" selamanya dan bisa
                    // dihapus dari daftar.
                    if !stream && self.downloads[pos].state == "progress" {
                        let d = &mut self.downloads[pos];
                        d.state = "failed".into();
                        d.speed = 0;
                        let (tab, path) = (d.tab, d.path.clone());
                        self.dl_forced.insert(id);
                        if let Some(i) = self.tab_index(tab) {
                            self.tabs[i].downloads_live = self.tabs[i].downloads_live.saturating_sub(1);
                        }
                        delete_download_files(&path);
                        self.save_downloads();
                        self.refresh_pages("downloads");
                        self.close_finished_popup(tab);
                    }
                }
            },
            "dl-pause" => {
                if let Some((job, _)) = self.dl_jobs.get(&id) {
                    job.pause();
                }
            }
            "dl-resume" => {
                if let Some((job, _)) = self.dl_jobs.get(&id) {
                    job.resume();
                }
                if self.dl_yield.remove(&id) {
                    self.dl_no_yield.insert(id);
                }
            }
            "dl-remove" | "dl-delete" => {
                let d = self.downloads.remove(pos);
                if kind == "dl-delete" {
                    delete_download_files(&d.path);
                }
                self.save_downloads();
                self.refresh_pages("downloads");
            }
            _ => {}
        }
        self.last_render_key.clear();
        self.render();
    }

    fn save_session(&self) {
        let keep = |t: &Tab| !is_newtab(&t.url) && !t.private && !matches!(internal_page(&t.url), Some("tasks" | "setup"));
        let one = |tabs: &[Tab], active: usize| SessionWindow {
            tabs: tabs.iter().filter(|t| keep(t)).map(|t| SessionTab { url: t.url.clone(), title: t.title.clone() }).collect(),
            active: tabs.iter().take(active).filter(|t| keep(t)).count(),
        };
        // Jendela saat ini menjadi jendela utama saat Ovner dibuka lagi; jendela lain ikut dipulihkan.
        let main = one(&self.tabs, self.active);
        let s = Session {
            tabs: main.tabs,
            active: main.active,
            windows: self.others.iter().map(|w| one(&w.tabs, w.active)).filter(|w| !w.tabs.is_empty()).collect(),
        };
        if let Ok(text) = serde_json::to_string(&s) {
            let _ = store::write_atomic(&data_dir().join("session.json"), text.as_bytes(), false);
        }
    }

    fn layout(&mut self) {
        let _ = self.toolbar.set_bounds(self.toolbar_rect());
        if let Some(sb) = &self.sidebar {
            let _ = sb.set_bounds(self.sidebar_rect());
        }
        if let Some((_, ep)) = &self.ext_panel {
            let _ = ep.set_bounds(self.ext_panel_rect());
        }
        for i in 0..self.tabs.len() {
            let r = self.rect_for(i);
            if let Some(wv) = &self.tabs[i].webview {
                let _ = wv.set_bounds(r);
            }
        }
    }

    /// Mulai split view: tab aktif di kiri, `partner` di kanan.
    fn start_split(&mut self, partner: usize) {
        if partner == self.active || partner >= self.tabs.len() {
            return;
        }
        self.split = Some(self.tabs[partner].id);
        let a = self.active;
        self.activate(a);
    }

    fn stop_split(&mut self) {
        if let Some(p) = self.split.take().and_then(|id| self.tab_index(id)) {
            if let Some(wv) = &self.tabs[p].webview {
                let _ = wv.set_visible(false);
            }
        }
        let a = self.active;
        self.activate(a);
    }

    fn inject_css(&self, i: usize, css: &str) {
        if css.is_empty() {
            return;
        }
        if let Some(wv) = &self.tabs[i].webview {
            let js = format!(
                "(function(c){{var s=document.getElementById('__ovner_sembunyi');if(!s){{s=document.createElement('style');\
                 s.id='__ovner_sembunyi';(document.head||document.documentElement).appendChild(s);}}s.textContent+=c;}})({});",
                serde_json::to_string(css).unwrap_or_default()
            );
            let _ = wv.evaluate_script(&js);
        }
    }

    fn blocking_active_for(&self, url: &str) -> bool {
        let s = self.settings.borrow();
        s.block_ads && s.cosmetic_filtering && !host_of(url).is_some_and(|h| s.is_exception(&h))
    }

    /// Kirim data ke halaman internal di tab `i`.
    fn push_page_state(&mut self, i: usize) {
        let Some(t) = self.tabs.get(i) else { return };
        let Some(name) = internal_page(&t.url).map(str::to_string) else { return };
        let (theme, lang) = (self.settings.borrow().theme.clone(), self.lang.code());
        let state = match name.as_str() {
            "settings" | "setup" => {
                let browsers: Vec<Value> = if name == "setup" || name == "settings" {
                    import::detect().into_iter().map(|(n, p)| json!({"name": n, "path": p.display().to_string()})).collect()
                } else {
                    Vec::new()
                };
                let catalog_view: Vec<Value> = {
                    let st = self.settings.borrow();
                    let sv = serde_json::to_value(&*st).unwrap_or_default();
                    catalog::CATALOG
                        .iter()
                        .map(|c| {
                            let on = match c.setting {
                                Some(k) => sv[k].as_bool().unwrap_or(false),
                                None => st.filter_lists.iter().any(|x| x.eq_ignore_ascii_case(c.id)),
                            };
                            json!({"id": c.id, "title": [c.title.0, c.title.1], "desc": c.desc, "on": on, "setting": c.setting, "regional": c.regional})
                        })
                        .collect()
                };
                json!({
                    "settings": &*self.settings.borrow(),
                    "lang": lang,
                    "version": update::display_version(),
                    "engine": wry::webview_version().unwrap_or_else(|_| "?".into()),
                    "lists": i18n::t(self.lang, if self.blocker.borrow().full { "d.lists_full" } else { "d.lists_builtin" }),
                    "data": data_dir().display().to_string(),
                    "browsers": browsers,
                    "catalog": catalog_view,
                    "defaultStatus": defaults::status(),
                })
            }
            "newtab" => json!({ "theme": theme, "lang": lang }),
            "downloads" => {
                let list: Vec<Value> = self.downloads.iter().rev().map(|d| self.download_view(d)).collect();
                json!({ "theme": theme, "lang": lang, "downloads": list })
            }
            "passwords" => {
                let s = self.settings.borrow();
                let logins: Vec<Value> = self
                    .vault
                    .logins()
                    .iter()
                    .map(|l| json!({"id": l.id, "site": l.site, "url": l.url, "user": l.username, "note": l.note, "used": l.used}))
                    .collect();
                let icons = self.store.icons_for(self.vault.logins().iter().map(|l| l.url.as_str()));
                json!({
                    "theme": theme, "lang": lang, "logins": logins, "icons": icons,
                    "settings": {"password_manager": s.password_manager, "password_autosignin": s.password_autosignin, "autofill": s.autofill},
                })
            }
            "history" => json!({ "theme": theme, "lang": lang, "history": self.store.search_history(&t.page_query, 500) }),
            "bookmarks" => {
                let icons = self.store.icons_for(self.store.bookmarks.iter().map(|b| b.url.as_str()));
                let browsers: Vec<Value> = import::detect().into_iter().map(|(n, p)| json!({"name": n, "path": p.display().to_string()})).collect();
                json!({ "theme": theme, "lang": lang, "bookmarks": self.store.bookmarks, "folders": self.store.all_folders(), "icons": icons, "browsers": browsers })
            }
            "tasks" => {
                let tabs: Vec<Value> = self
                    .tabs_with_shown()
                    .into_iter()
                    .map(|(t, shown)| {
                        json!({
                            "id": t.id, "title": t.title, "url": display_url(&t.url), "active": shown,
                            "sleeping": t.webview.is_none(), "suspended": t.suspended, "blocked": t.blocked.get(),
                            "zoom": t.zoom, "private": t.private, "js": t.js_heap, "cpu": t.tab_cpu,
                            "pid": t.proc_pid, "ram": t.proc_ram, "pcpu": t.proc_cpu, "shared": t.proc_shared,
                            "media": t.media_hidden_at.is_some() || t.webview.as_ref().is_some_and(playing_audio),
                        })
                    })
                    .collect();
                let procs: Vec<Value> = self
                    .stats
                    .iter()
                    .map(|p| {
                        // Seperti "WebView2: <judul>" di Task Manager Windows.
                        let mut titles: Vec<String> = self
                            .all_tabs()
                            .filter(|t| t.proc_pid == p.pid && p.pid != 0)
                            .map(|t| if t.title.is_empty() { display_url(&t.url) } else { t.title.clone() })
                            .collect();
                        // Proses toolbar/sidebar Ovner sendiri (di Task Manager Windows tampil
                        // sebagai "WebView2: about:blank").
                        if p.pid != 0 && self.ui_pids.contains(&p.pid) {
                            titles.insert(0, "Ovner (toolbar)".into());
                        }
                        json!({"pid": p.pid, "kind": p.kind, "working": p.working, "commit": p.commit, "cpu": p.cpu, "gpu": p.gpu, "gpuMem": p.gpu_mem, "tabs": titles})
                    })
                    .collect();
                let mapped = !self.renderer_frames.is_empty();
                json!({ "theme": theme, "lang": lang, "tabs": tabs, "procs": procs, "mapped": mapped, "mapOff": !self.frames_ok,
                        "stats": self.tab_stats })
            }
            "sessions" => {
                let open: Vec<Value> = self
                    .all_tabs()
                    .filter(|t| internal_page(&t.url).is_none() && !is_newtab(&t.url))
                    .map(|t| json!({"title": t.title, "url": t.url, "sleeping": t.webview.is_none()}))
                    .collect();
                let mut seen = HashSet::new();
                let dups = self.tabs.iter().filter(|t| !is_newtab(&t.url) && !seen.insert(t.url.trim_end_matches('/').to_string())).count();
                let urls = self.sessions.iter().flat_map(|x| x.tabs.iter().map(|t| t.url.as_str())).chain(self.tabs.iter().map(|t| t.url.as_str()));
                json!({ "theme": theme, "lang": lang, "sessions": self.sessions, "open": open, "dups": dups,
                        "removeOnOpen": self.settings.borrow().list_remove_on_open,
                        "closed": self.closed.iter().rev().take(15).collect::<Vec<_>>(), "stats": self.tab_stats,
                        "icons": self.store.icons_for(urls) })
            }
            "diagnostics" => {
                let v = self.diagnostics_report();
                json!({ "theme": theme, "lang": lang, "report": v })
            }
            "source" => json!({ "theme": theme, "lang": lang, "src": self.source_state(&t.url) }),
            _ => return,
        };
        if let Some(wv) = &self.tabs[i].webview {
            post_page(wv, "page", &state.to_string(), "window.ovnerPage && ovnerPage");
        }
    }

    /// Pengukuran berkala (dipanggil tiap tick): atur pemantau latar, minta metrik JavaScript
    /// tab yang tampil lewat DevTools, dan (Windows) peta proses halaman → tab.
    fn sample_usage(&mut self) {
        let tasks = self.tasks_open();
        let (app_on, tab_on) = {
            let s = self.settings.borrow();
            (s.usage_overlay_app, s.usage_overlay_tab)
        };
        // Semua jendela tersembunyi/diminimalkan: indikator tidak terlihat, pemantau proses diam.
        let hidden = self.all_background() && !tasks;
        let mode = if hidden { 0 } else if tasks || app_on { 2 } else if tab_on { 1 } else { 0 };
        usage::set_monitor(mode);
        if mode == 0 {
            return;
        }
        // Pengguna diam lebih dari 1 menit (tanpa mouse/keyboard): ukur tiap 3 detik saja.
        // Indikator Ovner di bilah judul tetap tiap 1 detik (sama dengan Task Manager Windows).
        let idle = win::idle_secs() >= 60 && !tasks && !app_on;
        usage::set_monitor_every(if idle { 3000 } else { 1000 });
        if self.stats_at.elapsed() < Duration::from_millis(if idle { 2900 } else { 900 }) {
            return;
        }
        self.stats_at = Instant::now();
        // Jendela yang diminimalkan/di tray tidak diukur kecuali Task Manager terbuka.
        self.each_window(|a| {
            if a.background && !tasks {
                return;
            }
            for j in 0..a.tabs.len() {
                let shown = a.is_shown(j);
                let t = &mut a.tabs[j];
                let Some(wv) = &t.webview else { continue };
                if t.suspended || (!shown && !tasks) {
                    continue;
                }
                if !t.perf_on {
                    win::cdp(wv, "Performance.enable", "{}");
                    t.perf_on = true;
                }
                let (p, id) = (a.proxy.clone(), t.id);
                win::cdp_call(wv, "Performance.getMetrics", "{}", move |r| send(&p, UserEvent::TabMetrics(id, r)));
            }
        });
        self.request_renderer_frames(tasks || tab_on);
    }

    /// Minta daftar proses halaman WebView2 beserta tabnya (paling sering tiap 3 detik).
    #[allow(unused_variables)]
    fn request_renderer_frames(&mut self, wanted: bool) {
        #[cfg(windows)]
        {
            if !wanted || !self.frames_ok || self.frames_pending || self.frames_at.elapsed() < Duration::from_secs(3) {
                if self.frames_pending && self.frames_at.elapsed() > Duration::from_secs(20) {
                    self.frames_pending = false;
                }
                return;
            }
            let Some(env) = self.env.clone() else { return };
            for t in self.tabs.iter_mut().chain(self.others.iter_mut().flat_map(|w| w.tabs.iter_mut())) {
                if t.frame_id.is_none() {
                    if let Some(wv) = &t.webview {
                        t.frame_id = win::main_frame_id(wv);
                    }
                }
            }
            let p = self.proxy.clone();
            self.frames_at = Instant::now();
            self.frames_pending =
                win::request_renderer_frames(&env, &data_dir().join(".proses-tab"), move |v| send(&p, UserEvent::RendererFrames(v)));
        }
    }

    /// Pasangkan sampel proses dengan tab: RAM dan CPU proses halaman tiap tab, seperti baris
    /// "WebView2: <judul>" di Task Manager Windows.
    fn assign_tab_procs(&mut self) {
        let by_pid: HashMap<u32, (u64, f64)> = self.stats.iter().map(|p| (p.pid, (p.working, p.cpu))).collect();
        let mut owner: HashMap<u32, u32> = HashMap::new();
        for (pid, frames) in &self.renderer_frames {
            for f in frames {
                owner.insert(*f, *pid);
            }
        }
        // Proses toolbar dan sidebar Ovner.
        if self.ui_frame.is_none() {
            self.ui_frame = win::main_frame_id(&self.toolbar);
        }
        self.ui_pids = self.ui_frame.and_then(|f| owner.get(&f).copied()).into_iter().collect();
        let mut shared: HashMap<u32, usize> = HashMap::new();
        for t in self.all_tabs() {
            if let Some(pid) = t.frame_id.and_then(|f| owner.get(&f)).filter(|_| t.webview.is_some()) {
                *shared.entry(*pid).or_default() += 1;
            }
        }
        for t in self.tabs.iter_mut().chain(self.others.iter_mut().flat_map(|w| w.tabs.iter_mut())) {
            let pid = t.frame_id.and_then(|f| owner.get(&f).copied()).filter(|_| t.webview.is_some());
            match pid {
                Some(pid) => {
                    let (ram, cpu) = by_pid.get(&pid).copied().unwrap_or((0, 0.0));
                    t.proc_pid = pid;
                    t.proc_ram = ram;
                    t.proc_cpu = cpu;
                    t.proc_shared = shared.get(&pid).copied().unwrap_or(1);
                }
                None => {
                    t.proc_pid = 0;
                    t.proc_ram = 0;
                    t.proc_cpu = 0.0;
                    t.proc_shared = 0;
                }
            }
        }
    }

    /// Kirim angka indikator pemakaian ke toolbar (terpisah dari render supaya ringan).
    fn push_usage(&self) {
        let v = {
            let s = self.settings.borrow();
            self.usage_view(&s)
        };
        self.update_caption(&v);
        let vt = v.to_string();
        post_page(&self.toolbar, "usage", &vt, "window.ovner && ovner.usage && ovner.usage");
        if let Some(sb) = &self.sidebar {
            post_page(sb, "usage", &vt, "window.ovner && ovner.usage && ovner.usage");
        }
    }

    /// Pekerjaan berkala (tiap 2 detik): tidurkan tab, rapikan RAM, ukur pemakaian, dsb.
    fn on_tick(&mut self) {
        let sleep_due = self.last_sleep_check.elapsed() >= SLEEP_CHECK;
        if sleep_due {
            self.last_sleep_check = Instant::now();
        }
        if self.codec_apply_at.is_some_and(|t| Instant::now() >= t) {
            self.apply_codec_inner(false);
            self.last_render_key.clear();
            self.render();
        }
        self.apply_pending_confirms();
        self.rescue_stalled();
        let late: Vec<u64> = self.rescue_finish.iter().filter(|(_, v)| v.2.elapsed() >= Duration::from_secs(3)).map(|(k, _)| *k).collect();
        for id in late {
            self.dl_forced.remove(&id);
            self.finish_rescue(id);
        }
        // Peta proses per tab dijaga tetap segar (paling sering tiap 25 detik): dipakai rapikan
        // RAM per renderer dan untuk memisahkan proses toolbar di log/diagnostik.
        if self.frames_at.elapsed() >= Duration::from_secs(25) {
            self.request_renderer_frames(true);
        }
        self.promote_waiting();
        self.start_due_races();
        self.decide_races();
        self.refresh_eco();
        if !self.dl_yield.is_empty() || self.downloads.iter().any(|d| d.state == "progress" && self.dl_meta.get(&d.id).is_some_and(|m| m.pdf)) {
            self.update_priority();
        }
        if let Some(due) = self.next_trim.filter(|_| self.downloading()) {
            // Jangan kosongkan working set proses jaringan selagi mengunduh: tunda.
            if Instant::now() >= due {
                self.next_trim = Some(Instant::now() + Duration::from_secs(30));
            }
        }
        let every = self.settings.borrow().trim_every_minutes as u64;
        if let Some(due) = self.next_trim.filter(|_| !self.downloading()) {
            if Instant::now() >= due {
                let force = std::mem::take(&mut self.trim_force);
                self.trim_smart(force);
                self.next_trim = (every > 0).then(|| Instant::now() + Duration::from_secs(every * 60));
            }
        } else if self.next_trim.is_none() && every > 0 {
            // Rapikan cerdas berkala juga saat jendela terbuka: hanya proses diam yang disentuh.
            self.next_trim = Some(Instant::now() + Duration::from_secs(every * 60));
        }
        self.check_trim_result();
        self.check_low_memory();
        self.bloat_tick();
        self.sample_usage();
        if self.icons_due.is_some_and(|d| Instant::now() >= d) {
            self.icons_due = None;
            self.fetch_missing_icons();
        }
        // Daftar filter dan update Ovner diperiksa lagi selama Ovner terbuka (dulu hanya saat
        // mulai: bila pagi itu jaringan kantor masih meminta login, daftar tetap lama seharian).
        if self.next_bg_check.is_none_or(|t| Instant::now() >= t) {
            let first = self.next_bg_check.is_none();
            self.next_bg_check = Some(Instant::now() + Duration::from_secs(15 * 60));
            if !first {
                let s = self.settings.borrow().clone();
                start_filter_update(self.proxy.clone(), s.clone());
                let due = UPDATE_RETRY.load(std::sync::atomic::Ordering::Relaxed) || self.last_update_check.elapsed() >= Duration::from_secs(6 * 3600);
                if due && s.check_updates && cfg!(windows) {
                    self.last_update_check = Instant::now();
                    background_update_check(self.proxy.clone(), 0);
                }
            }
        }
        // Setelah pekerjaan besar (mesin filter disusun ulang, PDF diukur, terjemahan, dst.),
        // kembalikan memori bebas ke Windows: tanpa ini heap Windows menahan halaman yang sudah
        // dilepas Rust, dan ovner.exe tampak tetap besar.
        if self.last_compact.elapsed() >= Duration::from_secs(60) {
            self.last_compact = Instant::now();
            let peak = heap::take_recent_peak();
            if peak.saturating_sub(heap::now()) >= 8 * 1_048_576 {
                let freed = win::compact_heaps();
                if freed >= 1_048_576 {
                    log(&format!("[ram] heap Windows dirapikan: {} MB dikembalikan (puncak heap Rust {} MB, sekarang {} MB)", freed / 1_048_576, peak / 1_048_576, heap::now() / 1_048_576));
                }
            }
        }
        if self.settings.borrow().metrics && self.last_metrics.elapsed() >= Duration::from_secs(60) {
            self.last_metrics = Instant::now();
            self.write_metrics();
            self.probe_youtube();
        }
        if self.settings.borrow().diagnostics && self.last_diag.elapsed() >= DIAG_EVERY {
            self.last_diag = Instant::now();
            if self.stats.is_empty() || self.stats_at.elapsed() > Duration::from_secs(10) {
                self.stats = self.sampler.sample(false);
            }
            let t = usage::total(&self.stats);
            // Jenis proses beserta RAM-nya (mis. "ovner 40MB"), supaya terlihat siapa yang membengkak.
            let kinds: Vec<String> = self
                .stats
                .iter()
                .map(|p| {
                    let k = if p.kind == "renderer" && self.ui_pids.contains(&p.pid) { "toolbar" } else { p.kind.as_str() };
                    format!("{k} {}MB", p.working / 1_048_576)
                })
                .collect();
            log(&format!(
                "[ram] INFO: catatan RAM: {} MB, CPU {:.1}%, {} proses [{}], {} tab ({} hidup)",
                t.working / 1_048_576,
                t.cpu,
                t.procs,
                kinds.join(","),
                self.all_tabs().count(),
                self.all_tabs().filter(|t| t.webview.is_some()).count()
            ));
            if self.settings.borrow().tab_anatomy {
                self.log_anatomy();
            }
        }
        self.store.flush();
        // Pekerjaan per jendela.
        self.each_window(|a| {
            if sleep_due {
                a.sleep_idle_tabs();
            }
            a.suspend_minimized();
            a.suspend_hidden_due();
            a.watch_popups();
            a.close_deferred_popups();
            a.check_background_media();
            a.render();
        });
        if self.eco_at.elapsed() >= Duration::from_secs(10) {
            self.eco_at = Instant::now();
            self.update_renderer_eco();
        }
    }

    /// Anatomi RAM tab (diagnostik): untuk ≤ 2 tab terbesar per jendela (≥ 150 MB), isi
    /// prosesnya menurut Chromium (heap JavaScript, jumlah elemen DOM, dokumen, frame, listener),
    /// supaya terlihat apa yang membuat tab itu besar.
    fn log_anatomy(&mut self) {
        self.each_window(|a| {
            let mut big: Vec<usize> = (0..a.tabs.len()).filter(|&j| {
                let t = &a.tabs[j];
                t.webview.is_some() && !t.suspended && t.proc_ram >= 150 * 1_048_576
            }).collect();
            big.sort_by_key(|&j| std::cmp::Reverse(a.tabs[j].proc_ram));
            for &j in big.iter().take(2) {
                let t = &a.tabs[j];
                let Some(wv) = &t.webview else { continue };
                let site = host_of(&t.url).unwrap_or_else(|| "?".into());
                let site = if t.proc_shared > 1 { format!("{site} (proses dipakai {} tab)", t.proc_shared) } else { site };
                let mb = t.proc_ram / 1_048_576;
                // Domain Performance yang sudah dinyalakan pengukur tab (perf_on) dibiarkan menyala.
                if !t.perf_on {
                    win::cdp(wv, "Performance.enable", "{}");
                }
                win::cdp_result(wv, "Performance.getMetrics", "{}", move |r| {
                    if let Some(line) = r.as_deref().and_then(|r| sites::anatomy_line(&site, mb, r)) {
                        log(&line);
                    }
                });
                if !t.perf_on {
                    win::cdp(wv, "Performance.disable", "{}");
                }
            }
        });
    }

    /// Jarak tick: 1 detik saat dipakai; 5 detik saat semua jendela tersembunyi dan tidak ada
    /// unduhan, supaya Ovner hampir tidak memakai CPU di tray/diminimalkan.
    fn tick_every(&self) -> Duration {
        let busy = self.downloading() || !self.pdf_race.is_empty() || !self.dl_waiting.is_empty() || !self.dl_jobs.is_empty() || !self.video_jobs.is_empty();
        if self.all_background() && !busy {
            Duration::from_secs(5)
        } else {
            TICK
        }
    }

    fn tasks_open(&self) -> bool {
        self.all_tabs().any(|t| internal_page(&t.url) == Some("tasks") && t.webview.is_some())
    }

    /// Hentikan media di tab yang ditinggal lebih lama dari setelan "berhenti setelah N menit".
    fn check_background_media(&mut self) {
        let (policy, mins) = {
            let s = self.settings.borrow();
            (s.background_media.clone(), s.background_media_minutes)
        };
        let limit = Duration::from_secs(mins as u64 * 60);
        let suspend = self.settings.borrow().suspend_hidden_tabs;
        for j in 0..self.tabs.len() {
            if self.is_shown(j) && !self.in_tray {
                self.tabs[j].media_hidden_at = None;
                continue;
            }
            let t = &mut self.tabs[j];
            let Some(since) = t.media_hidden_at else { continue };
            if policy == "timer" && since.elapsed() < limit {
                continue;
            }
            if policy == "keep" {
                continue;
            }
            t.media_hidden_at = None;
            if let Some(wv) = &t.webview {
                pause_media(wv);
                let frozen = suspend && t.downloads_live == 0;
                if frozen {
                    win::try_suspend(wv);
                    t.suspended = true;
                }
                log(&format!(
                    "[tidur] media di belakang dijeda{}: {} (aturan: {policy}{})",
                    if frozen { " dan tab dibekukan" } else { "" },
                    display_url(&t.url),
                    if policy == "timer" { format!(", {mins} menit") } else { String::new() }
                ));
            }
        }
    }

    /// Indikator pemakaian di bilah judul Windows, di kiri tombol minimize (Windows saja).
    fn update_caption(&self, v: &Value) {
        let mut parts: Vec<(String, bool)> = Vec::new();
        if !self.in_tray && !self.window.is_minimized() && self.window.fullscreen().is_none() {
            // Format Task Manager Windows: satu desimal, koma untuk bahasa Indonesia.
            let comma = self.lang.code() != "en";
            let dec = |x: f64| {
                let t = format!("{x:.1}");
                if comma {
                    t.replace('.', ",")
                } else {
                    t
                }
            };
            let mb = |b: u64| format!("{} MB", dec(b as f64 / 1_048_576.0));
            let pct = |c: f64| format!("{}%", dec(c));
            let n = |x: &Value| x.as_f64().unwrap_or(0.0);
            if let Some(a) = v["app"].as_object() {
                parts.push(("Ovner ".into(), false));
                parts.push((mb(n(&a["ram"]) as u64), true));
                if a.contains_key("own") {
                    parts.push((format!(" (ovner.exe {} · WebView2 ({}) {})", dec(n(&a["own"]) / 1_048_576.0), n(&a["wvn"]) as u64, dec(n(&a["wv"]) / 1_048_576.0)), false));
                }
                parts.push(("  ·  CPU ".into(), false));
                parts.push((pct(n(&a["cpu"])), true));
                parts.push(("  ·  GPU ".into(), false));
                parts.push((pct(n(&a["gpu"])), true));
            }
            if let Some(t) = v["tab"].as_object() {
                let tab = if self.lang.code() == "en" { "Tab" } else { "Tab" };
                parts.push((if parts.is_empty() { format!("{tab} ") } else { format!("     |     {tab} ") }, false));
                let ram = n(&t["ram"]) as u64;
                parts.push((if ram > 0 { mb(ram) } else { "—".into() }, true));
                if t["proc"] != json!(true) {
                    parts.push((" JS".into(), false));
                }
                parts.push(("  ·  CPU ".into(), false));
                parts.push((pct(n(&t["cpu"])), true));
            }
        }
        let theme = self.settings.borrow().theme.clone();
        let dark = match theme.as_str() {
            "dark" => true,
            "light" => false,
            _ => win::system_dark(),
        };
        #[cfg(windows)]
        {
            use tao::platform::windows::WindowExtWindows;
            win::caption_text(self.window.hwnd() as isize, &parts, dark, self.window.scale_factor());
        }
        #[cfg(not(windows))]
        let _ = (parts, dark);
    }

    /// Angka untuk indikator pemakaian di toolbar.
    fn usage_view(&self, s: &Settings) -> Value {
        if !(s.usage_overlay_app || s.usage_overlay_tab) || self.stats.is_empty() {
            return Value::Null;
        }
        let tot = usage::total(&self.stats);
        // Seperti Task Manager Windows: baris "Ovner" (ovner.exe) dan "WebView2 Manager (n)".
        let own: u64 = self.stats.iter().filter(|p| p.kind == "ovner").map(|p| p.working).sum();
        let wvn = self.stats.iter().filter(|p| p.kind != "ovner").count();
        let app = s.usage_overlay_app.then(|| json!({"ram": tot.working, "cpu": tot.cpu, "gpu": tot.gpu, "procs": tot.procs, "own": own, "wv": tot.working.saturating_sub(own), "wvn": wvn}));
        let tab = s
            .usage_overlay_tab
            .then(|| {
                self.tabs.get(self.active).filter(|t| t.webview.is_some()).map(|t| {
                    // RAM proses halaman (seperti Task Manager) bila diketahui; selain itu RAM JS.
                    let (ram, cpu, proc_) = if t.proc_pid != 0 { (t.proc_ram, t.proc_cpu, true) } else { (t.js_heap, t.tab_cpu, false) };
                    json!({"ram": ram, "cpu": cpu, "proc": proc_, "shared": t.proc_shared, "js": t.js_heap})
                })
            })
            .flatten();
        // Windows: angka tampil di bilah judul (dekat tombol minimize), bukan di baris tab.
        json!({"app": app, "tab": tab, "title": cfg!(windows)})
    }

    /// Paket diagnostik: satu berkas teks berisi laporan + hasil uji + tabel setelan, setelan
    /// (tanpa kata sandi: kata sandi ada di brankas terpisah), pengukuran 7 hari, dan semua log.
    /// `hide` = alamat situs dan nama pengguna Windows disembunyikan.
    fn save_diag_package(&self, hide: bool) -> Result<PathBuf, String> {
        let stamp: String = win::local_time().chars().take(16).filter(|c| c.is_ascii_digit()).collect();
        let dir = download_dir_of(&self.settings.borrow());
        let dir = if dir.is_dir() { dir } else { data_dir().to_path_buf() };
        let path = dir.join(format!("ovner-diagnostik-{stamp}.txt"));
        let mut t = String::new();
        t.push_str(&format!("==== Paket diagnostik Ovner {} · {} ====\n", update::display_version(), win::local_time()));
        t.push_str(if hide { "(alamat situs dan nama pengguna disembunyikan)\n" } else { "(alamat lengkap)\n" });
        t.push_str("\n## Laporan, hasil uji, dan tabel setelan\n");
        let mut report = self.diagnostics_report();
        if let Some(o) = report.as_object_mut() {
            o.remove("log");
        }
        t.push_str(&serde_json::to_string_pretty(&report).unwrap_or_default());
        t.push_str("\n\n## Setelan\n");
        t.push_str(&serde_json::to_string_pretty(&*self.settings.borrow()).unwrap_or_default());
        t.push_str("\n\n## Pengukuran tiap menit (terlama dulu)\n");
        let mut budget: usize = 8 * 1_048_576;
        let mut parts = Vec::new();
        for f in metrics::files(data_dir()) {
            let body = std::fs::read_to_string(&f).unwrap_or_default();
            if body.len() > budget {
                break;
            }
            budget -= body.len();
            parts.push(format!("# {}\n{body}", f.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()));
        }
        parts.reverse();
        t.push_str(&parts.join("\n"));
        t.push_str("\n\n## Log (terlama dulu)\n");
        logging::flush();
        for f in logging::files(data_dir()).into_iter().rev() {
            t.push_str(&format!("# {}\n", f.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()));
            t.push_str(&std::fs::read_to_string(&f).unwrap_or_default());
            t.push('\n');
        }
        let t = if hide { selftest::redact(&t) } else { t };
        std::fs::write(&path, t).map_err(|e| format!("{}: {e}", path.display()))?;
        log(&format!("[diag] paket diagnostik disimpan: {}{}", path.display(), if hide { " (alamat disembunyikan)" } else { "" }));
        Ok(path)
    }

    /// Laporan lengkap untuk halaman diagnostik dan "Salin laporan".
    fn diagnostics_report(&self) -> Value {
        let s = self.settings.borrow();
        let dir = data_dir();
        let lists: Vec<Value> = std::fs::read_dir(dir.join("filters"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let m = e.metadata().ok()?;
                let age = m.modified().ok().and_then(|t| t.elapsed().ok()).map(|d| d.as_secs() / 3600).unwrap_or(0);
                Some(json!({"name": e.file_name().to_string_lossy(), "kb": m.len() / 1024, "ageHours": age}))
            })
            .collect();
        let resources = blocker::load_resources(dir).len();
        let blocked = self.blocker.borrow().check("https://pagead2.googlesyndication.com/pagead/js/adsbygoogle.js", "https://contoh.id/", "script").block;
        let vault_ok = vault::self_test();
        let log_tail: Vec<String> = std::fs::read_to_string(dir.join("ovner.log"))
            .unwrap_or_default()
            .lines()
            .rev()
            .take(400)
            .map(str::to_string)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        let crashes: Vec<&String> = log_tail.iter().filter(|l| l.contains("PANIC") || logging::line_level(l) == "GALAT" || (logging::line_level(l).is_empty() && l.contains("gagal"))).collect();
        let total = usage::total(&self.stats);
        let exe = std::env::current_exe().unwrap_or_default();
        json!({
            "version": update::display_version(),
            "engine": wry::webview_version().unwrap_or_else(|_| "?".into()),
            "engineLatest": versions::cached_latest(&dir).unwrap_or_default(),
            "components": versions::COMPONENTS,
            "os": win::os_version(),
            "exe": exe.display().to_string(),
            "data": dir.display().to_string(),
            "portable": install::is_portable(&exe, false),
            "envCustom": self.env_error.is_none(),
            "envError": self.env_error,
            "args": self.browser_args,
            "preset": s.preset, "gpuMode": s.gpu_mode, "dns": s.secure_dns, "security": s.security_level,
            "antiblock": s.antiblock, "antiblockPort": self.antiblock_port,
            "tabProcMap": self.frames_ok, "tabProcMapped": self.renderer_frames.len(),
            "dark": format!("{}/{}", s.dark_mode, s.dark_engine), "dlEngine": s.dl_engine, "dlJobs": self.dl_jobs.len(),
            "antiblockConns": antiblock::CONNECTIONS.load(std::sync::atomic::Ordering::Relaxed),
            "dohOk": antiblock::DOH_OK.load(std::sync::atomic::Ordering::Relaxed),
            "dohFail": antiblock::DOH_FAIL.load(std::sync::atomic::Ordering::Relaxed),
            "blockerFull": self.blocker.borrow().full, "blockerTest": blocked, "lists": lists, "resources": resources,
            "vault": vault_ok, "bookmarks": self.store.bookmarks.len(), "icons": self.store.icon_count(),
            "tabs": self.all_tabs().count(), "tabsLive": self.all_tabs().filter(|t| t.webview.is_some()).count(),
            "windows": self.window_count(),
            "procs": total.procs, "ram": total.working, "cpu": total.cpu, "gpu": total.gpu, "gpuMem": total.gpu_mem,
            "kinds": self.stats.iter().map(|p| format!("{}:{}", p.kind, p.pid)).collect::<Vec<_>>(),
            "tests": self.diag,
            "settingRows": self.diag_rows,
            "diagState": self.diag_state,
            "counts": metrics::counts(),
            "logCategories": logging::CATEGORIES,
            "crashes": crashes,
            "log": log_tail,
        })
    }

    /// Tombol di Pengaturan → Sistem dan halaman Diagnostik. Mengembalikan true bila Ovner keluar.
    fn page_action(&mut self, i: usize, name: &str) -> bool {
        let exe = std::env::current_exe().unwrap_or_default();
        match name {
            "open-app-folder" => win::open_folder(exe.parent().unwrap_or(Path::new("."))),
            "open-data-folder" => win::open_folder(data_dir()),
            "open-log" => {
                let p = data_dir().join("ovner.log");
                win::open_path(&p.display().to_string(), false);
            }
            "diagnostics" => self.open_internal("diagnostics"),
            "default-browser-set" => {
                match defaults::register(&exe) {
                    Ok(_) => {
                        log("browser default: didaftarkan, membuka Aplikasi default Windows");
                        self.settings.borrow_mut().default_browser_registered = true;
                        self.settings.borrow().save(data_dir());
                        defaults::open_settings();
                    }
                    Err(e) => win::info(&format!("Ovner: {e}")),
                }
                self.push_page_state(i);
            }
            "default-browser-remove" => {
                defaults::unregister();
                log("browser default: pendaftaran Ovner dilepas");
                self.settings.borrow_mut().default_browser_registered = false;
                self.settings.borrow().save(data_dir());
                self.push_page_state(i);
            }
            "default-browser-refresh" => self.push_page_state(i),
            "update-filters" => {
                start_filter_update_forced(self.proxy.clone(), self.settings.borrow().clone());
                win::info(t(self.lang, "d.filters"));
            }
            "run-tests" => {
                self.run_diag_tests();
                self.push_page_state(i);
            }
            "save-package" | "save-package-private" => {
                match self.save_diag_package(name == "save-package-private") {
                    Ok(p) => {
                        win::open_path(&p.display().to_string(), true);
                        win::info(&format!("{}\n\n{}", t(self.lang, "d.package_saved"), p.display()));
                    }
                    Err(e) => win::info(&format!("{}\n\n{e}", t(self.lang, "d.package_failed"))),
                }
            }
            "copy-report" => {
                let report = serde_json::to_string_pretty(&self.diagnostics_report()).unwrap_or_default();
                win::set_clipboard(&report);
                win::info(t(self.lang, "d.report_copied"));
            }
            "uninstall" => {
                if !win::confirm(t(self.lang, "d.uninstall")) {
                    return false;
                }
                let portable = install::is_portable(&exe, false);
                let _ = win::set_autostart(false, &exe);
                install::remove_integration();
                if install::is_installed_copy(&exe) {
                    win::delete_dirs_later(&[data_dir(), &install::install_dir()]);
                    win::info(t(self.lang, "d.uninstalled"));
                } else {
                    let _ = portable;
                    win::delete_dirs_later(&[data_dir()]);
                    win::info(t(self.lang, "d.uninstalled_portable"));
                }
                log("dihapus dari pengaturan");
                return true;
            }
            _ => {}
        }
        false
    }

    /// Unduh ikon situs untuk bookmark yang belum punya ikon (sekali per sesi per situs).
    fn fetch_missing_icons(&mut self) {
        let hosts: Vec<String> = self.store.hosts_without_icon().into_iter().filter(|h| !self.icons_tried.contains(h)).take(150).collect();
        if hosts.is_empty() {
            return;
        }
        self.icons_tried.extend(hosts.iter().cloned());
        let p = self.proxy.clone();
        std::thread::spawn(move || {
            let tmp = std::env::temp_dir().join(format!("ovner-ikon-{}.bin", std::process::id()));
            for host in hosts {
                for url in [format!("https://{host}/favicon.ico"), format!("https://icons.duckduckgo.com/ip3/{host}.ico")] {
                    let _ = std::fs::remove_file(&tmp);
                    if win::download(&url, &tmp).is_ok() {
                        let bytes = std::fs::read(&tmp).unwrap_or_default();
                        if store::icon_mime(&bytes).is_some() && bytes.len() <= 64 * 1024 {
                            send(&p, UserEvent::IconFetched(host.clone(), bytes));
                            break;
                        }
                    }
                }
            }
            let _ = std::fs::remove_file(&tmp);
        });
    }

    /// Uji yang butuh jaringan dijalankan di latar.
    /// "Uji semua fitur": keadaan saat ini (langsung), lalu tabel setelan, uji tanpa internet,
    /// dan uji jaringan di latar. Lihat selftest.rs.
    fn run_diag_tests(&mut self) {
        if self.diag_state == "berjalan" {
            return;
        }
        self.diag.clear();
        self.diag_rows.clear();
        self.diag_state = "berjalan".into();
        log("[diag] uji semua fitur dimulai");
        let (items, special) = self.state_checks();
        self.diag.extend(items);
        let p = self.proxy.clone();
        let lang_id = self.lang == Lang::Id;
        let s = self.settings.borrow().clone();
        let args = self.browser_args.clone();
        let data = data_dir().to_path_buf();
        std::thread::spawn(move || {
            // Bukti dari log sesi ini dan penghitung hari ini: setelan yang efeknya sudah terlihat
            // (tab ditidurkan, RAM dirapikan, iklan diblokir, …) menjadi "ok" beserta buktinya.
            let mut special = special;
            let log_text = std::fs::read_to_string(data.join("ovner.log")).unwrap_or_default();
            let lines: Vec<String> = log_text.lines().map(str::to_string).collect();
            for (k, m) in selftest::proofs(&lines, &metrics::counts()) {
                special.entry(k).or_insert(("ok".into(), m));
            }
            send(&p, UserEvent::DiagRows(selftest::setting_rows(&s, &args, &special)));
            send(&p, UserEvent::DiagItems(selftest::offline_tests(&data, &s), false));
            send(&p, UserEvent::DiagItems(selftest::network_tests(&data, lang_id), true));
        });
    }

    fn on_diag_items(&mut self, items: Vec<Value>, done: bool) {
        self.diag.extend(items);
        if done {
            self.diag_state = win::local_time().chars().take(19).collect();
            let all: Vec<&Value> = self.diag.iter().chain(self.diag_rows.iter()).collect();
            let n = |st: &str| all.iter().filter(|v| v["status"] == st).count();
            let lvl = if n("gagal") > 0 { "GALAT" } else if n("peringatan") > 0 { "PERINGATAN" } else { "INFO" };
            log(&format!(
                "[diag] {lvl}: uji selesai: {} ok, {} info, {} peringatan, {} gagal, {} dilewati ({} uji fitur + {} setelan)",
                n("ok"),
                n("info"),
                n("peringatan"),
                n("gagal"),
                n("lewat"),
                self.diag.len(),
                self.diag_rows.len()
            ));
            for v in all.iter().filter(|v| v["status"] == "gagal" || v["status"] == "peringatan") {
                let name = v["name"].as_str().or(v["key"].as_str()).unwrap_or("?");
                log(&format!("[diag] {}: {} — {}", if v["status"] == "gagal" { "GALAT" } else { "PERINGATAN" }, name, v["msg"].as_str().unwrap_or("")));
            }
        }
        self.refresh_pages("diagnostics");
    }

    /// Uji yang membaca keadaan Ovner saat ini (di thread UI, cepat). Juga hasil khusus per
    /// setelan untuk tabel setelan.
    fn state_checks(&mut self) -> (Vec<Value>, selftest::Special) {
        use selftest::item;
        let mut out = Vec::new();
        let mut sp = selftest::Special::new();
        let mut set = |k: &str, st: &str, m: String| {
            sp.insert(k.to_string(), (st.to_string(), m));
        };
        let s = self.settings.borrow().clone();
        // Sistem
        out.push(item("Sistem", "Versi", "info", format!("Ovner {} · WebView2 {} · {}", update::display_version(), wry::webview_version().unwrap_or_default(), win::os_version())));
        out.push(item(
            "Sistem",
            "Environment WebView2 Ovner",
            if self.env_error.is_none() { "ok" } else { "peringatan" },
            self.env_error.clone().unwrap_or_else(|| "dipakai (argumen dan folder data Ovner berlaku)".into()),
        ));
        let applied = self.browser_args.starts_with(s.browser_args().trim());
        out.push(item(
            "Sistem",
            "Setelan mesin yang sedang berlaku",
            if applied { "ok" } else { "peringatan" },
            if applied { "argumen WebView2 sama dengan setelan".to_string() } else { "ada setelan mesin yang diubah setelah Ovner mulai: mulai ulang Ovner supaya berlaku".into() },
        ));
        out.push(item("Sistem", "Pemetaan proses per tab", if self.frames_ok { "ok" } else { "peringatan" }, format!("{} proses renderer terpetakan", self.renderer_frames.len())));
        out.push(item("Sistem", "Brankas sandi (DPAPI)", if vault::self_test() { "ok" } else { "gagal" }, "enkripsi lalu buka kembali"));
        // Hanya sesi ini (sejak baris "==== Ovner … mulai" terakhir): galat dari versi/sesi lama
        // (mis. baris RAM yang dulu salah dicap [crash]) tidak dihitung lagi. Laporan uji
        // diagnostik sendiri ([diag]) juga tidak dihitung.
        let recent = std::fs::read_to_string(data_dir().join("ovner.log")).unwrap_or_default();
        let session: Vec<&str> = {
            let all: Vec<&str> = recent.lines().collect();
            let start = all.iter().rposition(|l| l.contains("==== Ovner ") && l.contains(" mulai")).unwrap_or(0);
            all[start..].to_vec()
        };
        let panics = session.iter().filter(|l| l.contains("PANIC")).count();
        let galat: Vec<&&str> = session.iter().filter(|l| logging::line_level(l) == "GALAT" && !l.contains("[diag]")).collect();
        let last: Vec<String> = galat.iter().rev().take(3).map(|l| l.chars().skip(24).take(160).collect::<String>()).collect();
        out.push(item(
            "Sistem",
            "Crash/galat sejak Ovner dibuka",
            if panics > 0 { "gagal" } else if !galat.is_empty() { "peringatan" } else { "ok" },
            if galat.is_empty() { format!("{panics} panic, 0 baris GALAT") } else { format!("{panics} panic, {} baris GALAT; terakhir: {}", galat.len(), last.join(" | ")) },
        ));
        // Shields
        let blocked = self.blocker.borrow().check("https://pagead2.googlesyndication.com/pagead/js/adsbygoogle.js", "https://contoh.id/", "script").block;
        out.push(item("Shields", "Uji blokir iklan (adsbygoogle.js)", if blocked || !s.block_ads { "ok" } else { "gagal" }, if s.block_ads { if blocked { "diblokir" } else { "TIDAK diblokir" } } else { "pemblokir dimatikan" }));
        out.push(item("Shields", "Daftar filter lengkap", if self.blocker.borrow().full { "ok" } else { "peringatan" }, if self.blocker.borrow().full { "dipakai" } else { "belum, memakai daftar bawaan" }));
        let res = blocker::load_resources(data_dir()).len();
        out.push(item("Shields", "Scriptlet + resource pengganti", if res > 50 { "ok" } else { "peringatan" }, format!("{res}")));
        // Hanya daftar yang diunduh (zz-aturan-saya.txt = aturan sendiri, tidak diperbarui).
        let max_age = std::fs::read_dir(data_dir().join("filters"))
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| {
                let n = e.file_name().to_string_lossy().to_string();
                n.ends_with(".txt") && !n.starts_with("zz-")
            })
            .filter_map(|e| e.metadata().ok()?.modified().ok()?.elapsed().ok())
            .map(|d| d.as_secs() / 3600)
            .max()
            .unwrap_or(0);
        // Daftar besar diperbarui tiap REFRESH_AFTER (3 hari); beri kelonggaran sehari. (Dulu
        // dibandingkan dengan jam pembaruan daftar CEPAT x3, sehingga selalu memberi peringatan palsu.)
        let stale = s.auto_update_filters && max_age > blocker::REFRESH_AFTER.as_secs() / 3600 + 24;
        out.push(item("Shields", "Umur daftar filter", if stale { "peringatan" } else { "ok" }, format!("tertua {max_age} jam (daftar besar tiap {} jam, daftar cepat tiap {} jam)", blocker::REFRESH_AFTER.as_secs() / 3600, s.filter_update_hours)));
        if stale {
            set("auto_update_filters", "peringatan", format!("daftar filter tertua {max_age} jam"));
        }
        let (dok, dfail) = (antiblock::DOH_OK.load(std::sync::atomic::Ordering::Relaxed), antiblock::DOH_FAIL.load(std::sync::atomic::Ordering::Relaxed));
        set("secure_dns", "info", format!("DoH sesi ini: {dok} berhasil, {dfail} gagal"));
        // Tab dan tidur
        let mut lines = Vec::new();
        self.each_window(|a| {
            let plan: Vec<(usize, String)> = a.sleep_plan();
            for j in 0..a.tabs.len() {
                let t = &a.tabs[j];
                if t.webview.is_none() {
                    continue;
                }
                let why = if let Some((_, w)) = plan.iter().find(|(k, _)| *k == j) {
                    format!("akan ditidurkan ({w})")
                } else if let Some(g) = a.sleep_guard(j) {
                    format!("dilindungi: {g}")
                } else {
                    let mins = a.settings.borrow().sleep_tabs_minutes;
                    let left = (mins * 60).saturating_sub(t.last_active.elapsed().as_secs());
                    if mins == 0 { "hidup (slot N tab terakhir; aturan menit mati)".to_string() } else { format!("hidup (slot N tab terakhir / tidur dalam ±{} menit)", left.div_ceil(60)) }
                };
                lines.push(format!("{} — {why}{}", display_url(&t.url), if t.proc_ram > 0 { format!(" · {} MB", t.proc_ram / 1_048_576) } else { String::new() }));
            }
        });
        let total = self.all_tabs().count();
        out.push(item("Tab & tidur", &format!("{} tab hidup dari {total}", lines.len()), "info", lines.join("\n")));
        // RAM
        if let Some((tot, avail)) = win::mem_status() {
            let thr = memtrim::low_memory_threshold(tot);
            out.push(item(
                "RAM",
                "RAM Windows",
                if avail < thr { "peringatan" } else { "ok" },
                format!("tersedia {} MB dari {} MB; ambang \"hampir habis\" {} MB{}", avail / 1_048_576, tot / 1_048_576, thr / 1_048_576, if s.low_mem_sleep { "" } else { " (fitur mati)" }),
            ));
        }
        let kinds: HashMap<u32, String> = self.stats.iter().map(|p| (p.pid, p.kind.clone())).collect();
        let trims: Vec<String> = self
            .trimmer
            .describe()
            .into_iter()
            .map(|(pid, m, _, b)| format!("{} (pid {pid}): dirapikan {m} menit lalu, jeda ×{b}{}", kinds.get(&pid).map(String::as_str).unwrap_or("proses"), if b > 1 { " (pernah memantul)" } else { "" }))
            .collect();
        out.push(item("RAM", "Rapikan cerdas", "info", if trims.is_empty() { "belum ada proses yang dirapikan sesi ini".into() } else { trims.join("\n") }));
        let biggest = self.all_tabs().filter(|t| t.proc_shared <= 1).map(|t| (t.proc_ram, display_url(&t.url))).max();
        if let Some((ram, url)) = biggest.filter(|b| b.0 > 0) {
            let over = s.bloat_guard && ram > s.bloat_mb as u64 * 1_048_576;
            out.push(item("RAM", "Tab terbesar", if over { "peringatan" } else { "ok" }, format!("{url}: {} MB (batas penjaga {} MB)", ram / 1_048_576, s.bloat_mb)));
        }
        // Unduhan
        let dl = download_dir_of(&s);
        let probe = dl.join(".ovner-uji");
        let writable = std::fs::write(&probe, b"x").is_ok();
        let _ = std::fs::remove_file(&probe);
        let free = win::disk_free(&dl);
        let st = if !writable { "gagal" } else if free.is_some_and(|f| f < 1024 * 1_048_576) { "peringatan" } else { "ok" };
        let m = format!("{}{} · {} · sisa {}", dl.display(), if s.download_dir.trim().is_empty() { " (bawaan: Downloads Windows)" } else { "" }, if writable { "bisa ditulis" } else { "TIDAK bisa ditulis" }, free.map(|f| format!("{} MB", f / 1_048_576)).unwrap_or_else(|| "?".into()));
        out.push(item("Unduhan", "Folder unduhan", st, m.clone()));
        set("download_dir", st, m);
        // Video / codec
        let hw = if s.codec_hw.is_empty() { "belum diperiksa (diperiksa saat membuka YouTube)".to_string() } else { s.codec_hw.clone() };
        let (blocks, no60) = s.yt_codec_blocks();
        out.push(item("Video", "Codec YouTube", "info", format!("mode {} · dekoder GPU: {hw} · diblokir: {}{}", s.yt_codec, if blocks.is_empty() { "-".into() } else { blocks.join(", ") }, if no60 { " · tanpa 60 fps" } else { "" })));
        set("yt_codec", "info", format!("dekoder GPU: {hw}; diblokir: {}", if blocks.is_empty() { "-".into() } else { blocks.join(", ") }));
        let yt_open = self.all_tabs().any(|t| t.webview.is_some() && video::youtube_id(&t.url).is_some());
        out.push(item(
            "Video",
            "Subtitle lewat halaman YouTube",
            "lewat",
            if !s.video_subs_page {
                "dimatikan di Pengaturan".to_string()
            } else if yt_open {
                "tab video YouTube terbuka: dibuktikan saat mengunduh video dengan subtitle (log [subtitle])".into()
            } else {
                "butuh video YouTube sungguhan: dibuktikan saat mengunduh video dengan subtitle (log [subtitle])".into()
            },
        ));
        // Browser default dan autostart
        let ds = defaults::status();
        let reg_ok = !s.default_browser_registered || ds.registered;
        out.push(item(
            "Windows",
            "Browser default",
            if reg_ok { if ds.http && ds.https { "ok" } else { "info" } } else { "gagal" },
            format!("terdaftar {} · http {} · https {} · .html {} · .pdf {}", ds.registered, ds.http, ds.https, ds.html, ds.pdf),
        ));
        set("default_browser_registered", if reg_ok { "ok" } else { "gagal" }, format!("terdaftar di Windows: {}", ds.registered));
        if cfg!(windows) {
            let cmd = win::autostart_command();
            let ok = cmd.is_some() == s.autostart;
            let m = format!("registri Run: {}", cmd.unwrap_or_else(|| "(tidak ada)".into()));
            out.push(item("Windows", "Mulai bersama Windows", if ok { "ok" } else { "gagal" }, m.clone()));
            set("autostart", if ok { "ok" } else { "gagal" }, m);
        }
        // Isian teks yang bisa diperiksa.
        if !s.home_url.trim().is_empty() {
            let ok = url::Url::parse(s.home_url.trim()).is_ok();
            set("home_url", if ok { "ok" } else { "gagal" }, if ok { "alamat sah".into() } else { "bukan alamat yang sah".into() });
        }
        if s.search_engine.starts_with("http") {
            let ok = s.search_engine.contains("%s");
            set("search_engine", if ok { "ok" } else { "gagal" }, if ok { "alamat pencarian sendiri berisi %s".into() } else { "alamat pencarian sendiri tanpa %s".into() });
        }
        let bad_bangs: Vec<&String> = s.custom_bangs.iter().filter(|l| !l.trim().is_empty() && !(l.contains("%s") && l.split_whitespace().count() >= 2)).collect();
        if !s.custom_bangs.is_empty() {
            set("custom_bangs", if bad_bangs.is_empty() { "ok" } else { "peringatan" }, if bad_bangs.is_empty() { format!("{} bang sah", s.custom_bangs.len()) } else { format!("baris tidak dikenali: {bad_bangs:?}") });
        }
        if s.extensions_enabled {
            let missing: Vec<&String> = s.extension_dirs.iter().filter(|d| !Path::new(d.as_str()).is_dir()).collect();
            set("extension_dirs", if missing.is_empty() { "ok" } else { "gagal" }, if missing.is_empty() { format!("{} folder ada", s.extension_dirs.len()) } else { format!("folder tidak ada: {missing:?}") });
        }
        (out, sp)
    }

    /// Segarkan semua tab yang menampilkan halaman internal `name`.
    fn refresh_pages(&mut self, name: &str) {
        if !self.all_tabs().any(|t| internal_page(&t.url) == Some(name)) {
            return;
        }
        self.each_window(|a| {
            for i in 0..a.tabs.len() {
                if internal_page(&a.tabs[i].url) == Some(name) {
                    a.push_page_state(i);
                }
            }
        });
    }

    fn zoom_active(&mut self, dir: i32) {
        let i = self.active;
        let Some(t) = self.tabs.get_mut(i) else { return };
        let cur = t.zoom;
        let z = if dir == 0 {
            100
        } else {
            let pos = ZOOM_STEPS.iter().position(|&z| z >= cur).unwrap_or(7);
            let next = (pos as i32 + dir).clamp(0, ZOOM_STEPS.len() as i32 - 1) as usize;
            ZOOM_STEPS[next]
        };
        t.zoom = z;
        if let Some(wv) = &t.webview {
            let _ = wv.zoom(z as f64 / 100.0);
        }
    }

    fn apply_setting_side_effects(&mut self, key: &str) {
        let s = self.settings.borrow().clone();
        match key {
            "extension_dirs" | "extensions_enabled" => {
                self.refresh_ext_infos();
                self.each_window(|a| {
                    a.last_render_key.clear();
                    a.render();
                });
            }
            "autostart" => {
                let exe = if install::is_installed_copy(&std::env::current_exe().unwrap_or_default()) {
                    install::installed_exe()
                } else {
                    std::env::current_exe().unwrap_or_default()
                };
                if let Err(e) = win::set_autostart(s.autostart, &exe) {
                    log(&format!("autostart: {e}"));
                }
            }
            "theme" => {
                #[cfg(windows)]
                {
                    use wry::WebViewExtWindows;
                    let th = wry_theme(&s.theme);
                    self.each_window(|a| {
                        let _ = a.toolbar.set_theme(th);
                        if let Some(sb) = &a.sidebar {
                            let _ = sb.set_theme(th);
                        }
                    });
                    for t in self.all_tabs() {
                        if let Some(wv) = &t.webview {
                            let _ = wv.set_theme(th);
                        }
                    }
                }
                let theme = s.theme.clone();
                self.each_window(|a| {
                    a.window.set_theme(match theme.as_str() {
                        "light" => Some(tao::window::Theme::Light),
                        "dark" => Some(tao::window::Theme::Dark),
                        _ => None,
                    })
                });
            }
            "dark_mode" | "dark_engine" | "dark_brightness" | "dark_contrast" | "dark_sepia" | "dark_grayscale" | "dark_on_sites" | "dark_off_sites" => {
                self.apply_dark_live();
            }
            "ui_font" => {
                set_ui_font(&s.ui_font);
                let js = font_js();
                self.each_window(|a| {
                    let _ = a.toolbar.evaluate_script(&js);
                    if let Some(sb) = &a.sidebar {
                        let _ = sb.evaluate_script(&js);
                    }
                });
                for t in self.all_tabs() {
                    if let (Some(wv), true) = (&t.webview, internal_page(&t.url).is_some()) {
                        let _ = wv.evaluate_script(&js);
                    }
                }
            }
            "block_ads" | "exceptions" | "cosmetic_filtering" => {
                if let Some(wv) = self.active_webview() {
                    let _ = wv.reload();
                }
            }
            "language" => {
                self.lang = i18n::resolve(&s.language);
                self.menus = build_menus(self.lang);
                if let Some(tray) = &self._tray {
                    let _ = tray.set_menu(Some(Box::new(self.menus.tray.clone())));
                }
                for name in ["settings", "history", "bookmarks", "tasks", "setup"] {
                    self.refresh_pages(name);
                }
                self.each_window(|a| {
                    a.last_render_key.clear();
                    a.render();
                });
            }
            "custom_rules" => {
                if blocker::write_custom_rules(data_dir(), &s.custom_rules) {
                    start_filter_update(self.proxy.clone(), s.clone());
                }
            }
            "block_cookie_notices" | "custom_lists" | "filter_lists" => start_filter_update(self.proxy.clone(), s.clone()),
            // Skrip halaman dibuat saat tab dibangun: tandai semua tab untuk dibangun ulang.
            "autofill" | "password_manager" | "password_autosignin" => {
                for t in self.all_tabs() {
                    if let Some(wv) = &t.webview {
                        win::tune_webview(wv, &s);
                    }
                }
                self.refresh_pages("passwords");
            }
            "usage_overlay_app" | "usage_overlay_tab" => {
                self.stats_at = Instant::now() - Duration::from_secs(5);
                self.sample_usage();
                self.push_usage();
            }
            // Codec YouTube dari halaman Pengaturan: langsung berlaku di tab YouTube.
            "yt_codec" | "yt_block_av1" | "yt_block_vp9" | "yt_block_vp8" | "yt_block_h264" | "yt_block_60fps" | "yt_block_opus" | "yt_block_aac"
            | "yt_no_loudness" => {
                if self.any_youtube_tab() {
                    self.codec_apply_at = Some(Instant::now() + CODEC_DEBOUNCE);
                }
            }
            "letterboxing" | "vertical_tabs" => {
                self.each_window(|a| {
                    a.ensure_sidebar();
                    a.layout();
                    a.last_render_key.clear();
                    a.render();
                });
            }
            "block_annoyances" | "strip_tracking_params" => start_filter_update(self.proxy.clone(), s.clone()),
            "security_level" | "script_allowed" => {
                if let Some(wv) = self.active_webview() {
                    let _ = wv.reload();
                }
            }
            "farbling" | "farbling_off" | "spellcheck" | "disable_beforeunload" | "de_amp" | "user_css" | "hide_webview2" | "uniform_fingerprint"
            | "uniform_utc" | "referrer_policy" | "gpu_mode" => {
                self.script_gen += 1;
                self.each_window(|a| a.rebuild_shown());
            }
            _ => {}
        }
        self.last_render_key.clear();
        self.render();
    }

    /// Tambah aturan "sembunyikan elemen" dari pemilih elemen untuk situs tab `i`.
    fn add_hide_rule(&mut self, i: usize, selector: &str) {
        let Some(host) = host_of(&self.tabs[i].url) else { return };
        let host = settings::norm_host(&host);
        let sel = selector.trim();
        if sel.is_empty() || sel.contains('\n') || sel.len() > 500 {
            return;
        }
        let rule = format!("{host}##{sel}");
        let rules = {
            let mut st = self.settings.borrow_mut();
            if !st.custom_rules.lines().any(|l| l.trim() == rule) {
                if !st.custom_rules.is_empty() && !st.custom_rules.ends_with('\n') {
                    st.custom_rules.push('\n');
                }
                st.custom_rules.push_str(&rule);
            }
            st.save(data_dir());
            st.custom_rules.clone()
        };
        log(&format!("aturan sendiri: {rule}"));
        if blocker::write_custom_rules(data_dir(), &rules) {
            start_filter_update(self.proxy.clone(), self.settings.borrow().clone());
        }
        self.refresh_pages("settings");
    }

    /// Host (tanpa www.) tab aktif bila halaman web biasa.
    fn active_site(&self) -> Option<String> {
        self.tabs.get(self.active).filter(|t| internal_page(&t.url).is_none()).and_then(|t| host_of(&t.url)).map(|h| settings::norm_host(&h))
    }

    /// Mode gelap situs: "on", "off", atau "default" (ikut setelan umum). Langsung berlaku.
    fn set_dark_site(&mut self, host: &str, value: &str) {
        {
            let mut st = self.settings.borrow_mut();
            st.dark_on_sites.retain(|h| h != host);
            st.dark_off_sites.retain(|h| h != host);
            let default_on = match st.dark_mode.as_str() {
                "on" => true,
                "system" => shields::system_dark(),
                _ => false,
            };
            match value {
                "on" if !default_on => st.dark_on_sites.push(host.to_string()),
                "off" if default_on => st.dark_off_sites.push(host.to_string()),
                _ => {}
            }
            st.save(data_dir());
        }
        self.apply_dark_live();
        self.refresh_pages("settings");
        self.last_render_key.clear();
        self.render();
    }

    /// Panel unduhan bawaan WebView2 sempat terbuka (sudah ditutup): tampilkan gelembung
    /// Download box v2 di jendela tab itu.
    fn on_default_dl_dialog(&mut self, tab: u64) {
        if let Some(no) = self.win_of_tab(tab) {
            self.switch_to(no);
        }
        log("panel unduhan bawaan WebView2 ditutup, diganti Download box v2");
        self.dl_bubble = true;
        self.last_render_key.clear();
        self.render();
    }

    /// Ada tab YouTube yang hidup (WebView-nya ada) di jendela mana pun.
    fn any_youtube_tab(&self) -> bool {
        self.all_tabs().any(|t| t.webview.is_some() && video::is_youtube(&t.url))
    }

    /// Bangun ulang tab YouTube di semua jendela supaya setelan codec baru dipakai (YouTube
    /// memilih codec saat halaman dimuat). Tab lain tidak tersentuh.
    fn apply_codec(&mut self) {
        self.apply_codec_inner(true);
    }

    /// `force`: tombol "Terapkan" selalu memuat ulang. Tanpa `force` (perubahan dari Pengaturan),
    /// tab tidak disentuh bila codec yang efektif sama dengan yang sudah dipakai halaman.
    fn apply_codec_inner(&mut self, force: bool) {
        self.codec_dirty = false;
        self.codec_apply_at = None;
        let (b, no60) = self.settings.borrow().yt_codec_blocks();
        let key = codec_key(&b, no60, self.settings.borrow().yt_no_loudness);
        {
            let mut last = CODEC_APPLIED.lock().unwrap_or_else(|e| e.into_inner());
            if !force && last.as_deref() == Some(key.as_str()) {
                log("codec YouTube: setelan efektif tidak berubah, tab tidak dimuat ulang");
                return;
            }
            *last = Some(key);
        }
        let mut n = 0;
        self.each_window(|a| {
            let list: Vec<usize> = (0..a.tabs.len()).filter(|&j| a.tabs[j].webview.is_some() && video::is_youtube(&a.tabs[j].url)).collect();
            for j in list {
                a.rebuild_tab(j);
                n += 1;
            }
        });
        log(&format!("codec YouTube: blokir {b:?}{}; {n} tab dimuat ulang", if no60 { " + >30fps" } else { "" }));
    }

    /// Data panel codec untuk toolbar.
    fn codec_state(&self, s: &Settings) -> Value {
        let (blocked, no60) = s.yt_codec_blocks();
        let (h264, vp9, av1) = s.codec_hw();
        let site = self.tabs.get(self.active).is_some_and(|t| video::is_youtube(&t.url));
        json!({
            "mode": s.yt_codec,
            "manual": {
                "av1": s.yt_block_av1, "vp9": s.yt_block_vp9, "vp8": s.yt_block_vp8, "h264": s.yt_block_h264,
                "fps60": s.yt_block_60fps, "opus": s.yt_block_opus, "aac": s.yt_block_aac,
            },
            "noLN": s.yt_no_loudness,
            "blocked": blocked,
            "no60": no60,
            "hw": {"h264": h264, "vp9": vp9, "av1": av1},
            "gpuOff": s.gpu_mode == "off",
            "dirty": self.codec_dirty,
            "yt": site,
        })
    }

    /// Codec yang sedang diputar tab YouTube aktif (seperti "Stats for nerds").
    fn query_codec_now(&mut self) {
        let no = self.win_no;
        if let Some(wv) = self.tabs.get(self.active).filter(|t| video::is_youtube(&t.url)).and_then(|t| t.webview.as_ref()) {
            let p = self.proxy.clone();
            let js = "(function(){try{var p=document.getElementById('movie_player');var s=p&&p.getStatsForNerds&&p.getStatsForNerds();\
                      var v=document.querySelector('video.html5-main-video')||document.querySelector('video');\
                      var q=v&&v.getVideoPlaybackQuality?v.getVideoPlaybackQuality():null;\
                      if(!s&&!v)return null;\
                      return {codecs:String(s&&s.codecs||''),res:String(s&&s.resolution||''),w:v?v.videoWidth:0,h:v?v.videoHeight:0,\
                      drop:q?q.droppedVideoFrames:null,total:q?q.totalVideoFrames:null,playing:!!(v&&!v.paused)};}catch(e){return null}})()";
            if wv.evaluate_script_with_callback(js, move |r| send(&p, UserEvent::CodecNow(no, r))).is_ok() {
                return;
            }
        }
        post_page(&self.toolbar, "codecNow", "null", "window.ovner && ovner.codecNow");
    }

    /// Terapkan mode gelap ke semua tab yang hidup tanpa memuat ulang.
    fn apply_dark_live(&mut self) {
        let s = self.settings.borrow().clone();
        for t in self.all_tabs() {
            let Some(wv) = &t.webview else { continue };
            if internal_page(&t.url).is_some() || t.suspended {
                continue;
            }
            let host = host_of(&t.url).map(|h| settings::norm_host(&h)).unwrap_or_default();
            let engine = s.dark_for(&host, shields::system_dark());
            let (m, p) = shields::dark_cdp(&s, &host);
            win::cdp(wv, m, p);
            let _ = wv.evaluate_script(&shields::dark_live_script(&s, engine.filter(|e| *e != "chromium")));
        }
    }

    /// Hapus cookie, sesi, cache, dan penyimpanan situs ini (semua subdomainnya), lalu muat
    /// ulang tab yang membukanya. Untuk aplikasi yang macet karena sesi lama rusak.
    fn clear_site_data(&mut self, host: &str) {
        let base = netfilter_base_domain(host);
        let mut origins: Vec<String> = Vec::new();
        for t in self.all_tabs() {
            if let Some(h) = host_of(&t.url) {
                if netfilter_base_domain(&h) == base {
                    for scheme in ["https", "http"] {
                        let o = format!("{scheme}://{h}");
                        if !origins.contains(&o) {
                            origins.push(o);
                        }
                    }
                }
            }
        }
        for o in [format!("https://{base}"), format!("https://www.{base}"), format!("https://{host}")] {
            if !origins.contains(&o) {
                origins.push(o);
            }
        }
        let Some(tab) = self.tabs.get(self.active) else { return };
        let Some(wv) = tab.webview.as_ref() else { return };
        let tab_id = tab.id;
        for o in &origins {
            let p = json!({"origin": o, "storageTypes": "all"}).to_string();
            win::cdp(wv, "Storage.clearDataForOrigin", &p);
        }
        // Cookie domain induk (.bpjsketenagakerjaan.go.id) ikut terhapus lewat daftar cookie.
        let p = json!({"urls": origins}).to_string();
        let proxy = self.proxy.clone();
        let b2 = base.clone();
        win::cdp_call(wv, "Network.getCookies", &p, move |r| send(&proxy, UserEvent::DeleteCookies(tab_id, b2, r)));
        log(&format!("data situs dihapus: {base} ({} origin)", origins.len()));
        #[cfg(not(windows))]
        self.reload_site(&base);
    }

    fn reload_site(&self, base: &str) {
        for t in self.all_tabs() {
            if let (Some(w), Some(h)) = (&t.webview, host_of(&t.url)) {
                if netfilter_base_domain(&h) == base {
                    let _ = w.reload();
                }
            }
        }
    }

    /// Simpan satu kejadian DevTools yang menarik untuk laporan masalah halaman.
    fn on_problem(&mut self, id: u64, name: &str, j: &str) {
        let Some(i) = self.tab_index(id) else { return };
        if !self.tabs[i].recording || self.problems.len() >= 3000 {
            return;
        }
        if name == "ovner" {
            let secs = self.record_at.elapsed().as_secs_f32();
            self.problems.push(format!("+{secs:.1}s {}", j.chars().take(600).collect::<String>()));
            return;
        }
        let v: Value = serde_json::from_str(j).unwrap_or_default();
        // Isu DevTools yang hanya saran (label formulir, cookie lambat, quirks, API usang) tidak
        // membantu mencari penyebab halaman rusak dan membanjiri laporan.
        if name == "Audits.issueAdded" {
            let d = v["issue"].to_string();
            if ["FormLabel", "FormEmptyIdAndName", "FormAutocomplete", "DocumentCookie", "QuirksModeIssue", "DeprecationIssue", "NavigationEntryMarkedSkippable", "FormInputWithNoLabel", "FormDuplicateId"].iter().any(|k| d.contains(k)) {
                return;
            }
        }
        let cut = |s: &str, n: usize| s.chars().take(n).collect::<String>();
        let line = match name {
            "Runtime.exceptionThrown" => {
                let d = &v["exceptionDetails"];
                let msg = d["exception"]["description"].as_str().or(d["text"].as_str()).unwrap_or("");
                format!("JS-ERROR {} @ {}:{}", cut(msg, 400), d["url"].as_str().unwrap_or(""), d["lineNumber"])
            }
            "Runtime.consoleAPICalled" => {
                let kind = v["type"].as_str().unwrap_or("");
                if kind != "error" && kind != "warning" {
                    return;
                }
                let args: Vec<String> = v["args"].as_array().into_iter().flatten().map(|a| a["value"].as_str().map(str::to_string).unwrap_or_else(|| a["description"].as_str().unwrap_or("").to_string())).collect();
                format!("CONSOLE-{} {}", kind.to_uppercase(), cut(&args.join(" "), 400))
            }
            "Log.entryAdded" => {
                let e = &v["entry"];
                if e["level"] == "verbose" || e["level"] == "info" {
                    return;
                }
                format!("LOG-{} [{}] {} {}", e["level"].as_str().unwrap_or(""), e["source"].as_str().unwrap_or(""), cut(e["text"].as_str().unwrap_or(""), 400), e["url"].as_str().unwrap_or(""))
            }
            "Network.loadingFailed" => format!(
                "NET-FAIL {} {} blocked={} cors={} canceled={}",
                v["type"].as_str().unwrap_or(""),
                v["errorText"].as_str().unwrap_or(""),
                v["blockedReason"],
                v["corsErrorStatus"]["corsError"],
                v["canceled"]
            ),
            "Network.responseReceived" => {
                let r = &v["response"];
                let status = r["status"].as_i64().unwrap_or(0);
                let doc = v["type"] == "Document";
                if status < 400 && !doc {
                    return;
                }
                format!("HTTP-{status} {} {}", v["type"].as_str().unwrap_or(""), cut(r["url"].as_str().unwrap_or(""), 300))
            }
            // Halaman (dokumen): metode, alamat, dan pengalihan (302 → Location).
            "Network.requestWillBeSent" => {
                if v["type"] != "Document" {
                    return;
                }
                let req = &v["request"];
                let redir = &v["redirectResponse"];
                let from = if redir.is_object() { format!(" (dialihkan dari HTTP-{} {})", redir["status"], cut(redir["url"].as_str().unwrap_or(""), 200)) } else { String::new() };
                format!("DOC-REQ {} {}{from}", req["method"].as_str().unwrap_or(""), cut(req["url"].as_str().unwrap_or(""), 300))
            }
            // Cookie yang ditolak mesin (penyebab umum login/logout macet).
            "Network.responseReceivedExtraInfo" => {
                let blocked: Vec<String> = v["blockedCookies"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|c| format!("{}={:?}", c["cookie"]["name"].as_str().or(c["cookieLine"].as_str().map(|l| l.split('=').next().unwrap_or(""))).unwrap_or("?"), c["blockedReasons"]))
                    .collect();
                if blocked.is_empty() {
                    return;
                }
                format!("COOKIE-BLOCKED {}", cut(&blocked.join("; "), 500))
            }
            "Audits.issueAdded" => format!("ISSUE {}", cut(&v["issue"].to_string(), 600)),
            _ => return,
        };
        // Permintaan gagal tidak membawa alamat: cari dari requestId di baris lain tidak perlu,
        // cukup sertakan requestId untuk dicocokkan.
        let line = if name == "Network.loadingFailed" { format!("{line} req={}", v["requestId"].as_str().unwrap_or("")) } else { line };
        // Waktu sejak mulai merekam, supaya urutan kejadian jelas.
        let secs = self.record_at.elapsed().as_secs_f32();
        self.problems.push(format!("+{secs:.1}s {line}"));
    }

    /// Tutup tab yang alamatnya sama (seperti Duplicate Cleaner TabWars): yang aktif tetap.
    fn close_duplicates(&mut self) {
        let mut seen: HashSet<String> = HashSet::new();
        if let Some(t) = self.tabs.get(self.active) {
            seen.insert(t.url.trim_end_matches('/').to_string());
        }
        let mut closed = 0;
        let mut j = 0;
        while j < self.tabs.len() {
            let key = self.tabs[j].url.trim_end_matches('/').to_string();
            if j != self.active && !is_newtab(&key) && !seen.insert(key) {
                self.close_tab(j);
                closed += 1;
                continue;
            }
            j += 1;
        }
        if closed > 0 {
            self.tab_stats.duplicates += closed;
            self.save_tab_stats();
        }
        log(&format!("tab duplikat ditutup: {closed}"));
    }

    /// Ubah salah satu daftar per situs (skrip/sidik jari) untuk tab aktif, lalu muat ulang.
    fn toggle_site(&mut self, which: &str) {
        let Some(host) = self.tabs.get(self.active).filter(|t| internal_page(&t.url).is_none()).and_then(|t| host_of(&t.url)) else { return };
        {
            let mut st = self.settings.borrow_mut();
            let list = if which == "scripts" { &mut st.script_blocked } else { &mut st.farbling_off };
            toggle_host(list, &host);
            st.save(data_dir());
        }
        if which == "fp" {
            self.script_gen += 1;
            let a = self.active;
            self.rebuild_tab(a);
        } else if let Some(wv) = self.active_webview() {
            // Navigation handler mengatur JavaScript lalu memuat ulang dengan setelan baru.
            let _ = wv.reload();
        }
        self.refresh_pages("settings");
        self.last_render_key.clear();
        self.render();
    }

    /// Seret-dan-lepas bookmark/folder (bilah bookmark, menu folder, halaman Bookmark).
    fn move_bookmark(&mut self, msg: &Value) {
        let g = |k: &str| msg[k].as_str().filter(|v| !v.is_empty());
        self.store.move_item(g("url"), g("folder"), msg["dest"].as_str().unwrap_or(""), g("beforeUrl"), g("beforeFolder"));
        self.bookmarks_changed();
    }

    fn bookmarks_changed(&mut self) {
        self.refresh_pages("bookmarks");
        self.last_render_key.clear();
        self.render();
    }

    /// Impor bookmark dari berkas Bookmarks browser lain.
    fn import_bookmarks(&mut self, path: Option<&str>) -> String {
        let found = import::detect();
        let targets: Vec<(String, std::path::PathBuf)> = match path {
            Some(p) => found.into_iter().filter(|(_, f)| f.display().to_string() == p).collect(),
            None => found,
        };
        if targets.is_empty() {
            return t(self.lang, "d.import_none").to_string();
        }
        let mut msgs = Vec::new();
        for (name, file) in targets {
            let n = self.store.add_bookmarks(&import::read_bookmarks(&file));
            msgs.push(tf(self.lang, "d.imported", &[("n", &n.to_string()), ("b", &name)]));
        }
        // Ikon situs bookmark baru diunduh sebentar lagi.
        self.icons_due = Some(Instant::now() + Duration::from_secs(3));
        self.refresh_pages("bookmarks");
        self.last_render_key.clear();
        self.render();
        msgs.join("\n")
    }

    // ---- pesan dari halaman --------------------------------------------------

    /// Halaman situs AI dimuat (pesan "ai-page" dari ui/sites.js): kurangi animasi bila diminta.
    fn on_ai_page(&mut self, i: usize, url: &str) {
        let Some(h) = host_of(url) else { return };
        let (listed, motion, telemetry, lazy) = {
            let s = self.settings.borrow();
            (settings::host_in(&s.ai_sites, &h), s.ai_reduce_motion, s.ai_block_telemetry, s.ai_lazy_render)
        };
        if !listed {
            return;
        }
        let t = &mut self.tabs[i];
        let Some(wv) = &t.webview else { return };
        if motion {
            win::cdp(wv, "Emulation.setEmulatedMedia", r#"{"features":[{"name":"prefers-reduced-motion","value":"reduce"}]}"#);
            t.ai_motion = true;
        } else if t.ai_motion {
            win::cdp(wv, "Emulation.setEmulatedMedia", r#"{"features":[]}"#);
            t.ai_motion = false;
        }
        let yn = |b: bool| if b { "ya" } else { "tidak" };
        log(&format!("[ai] halaman AI {h}: telemetri diblokir {}, pesan lama tidak digambar {}, animasi dikurangi {}", yn(telemetry), yn(lazy), yn(motion)));
    }

    /// Permintaan data YouTube dari ui/sites.js (SponsorBlock, RYD, DeArrow). Selalu dijawab
    /// (null bila fitur mati/gagal) supaya halaman tidak menunggu.
    fn on_yt_api(&mut self, id: u64, url: &str, msg: &Value) {
        if !video::is_youtube(url) {
            return;
        }
        let k = msg["k"].as_str().unwrap_or("");
        if k == "log" {
            let m: String = msg["m"].as_str().unwrap_or("").chars().filter(|c| !c.is_control()).take(120).collect();
            if !m.is_empty() {
                log(&format!("[youtube] {m}"));
            }
            return;
        }
        let q = msg["q"].as_u64().unwrap_or(0);
        if q == 0 || q > 1 << 40 {
            return;
        }
        let vid = msg["v"].as_str().filter(|v| sites::valid_video_id(v)).map(str::to_string);
        type Job = Box<dyn FnOnce() -> Value + Send>;
        let job: Option<Job> = {
            let s = self.settings.borrow();
            match (k, vid) {
                ("sb", Some(v)) if s.yt_sponsorblock => {
                    let cats = s.yt_sb_categories.clone();
                    Some(Box::new(move || match sites::fetch_sponsorblock(&v, &cats) {
                        Ok(segs) => {
                            if !segs.is_empty() {
                                log(&format!("[youtube] SponsorBlock: {} segmen akan dilewati", segs.len()));
                            }
                            Value::Array(segs)
                        }
                        Err(e) => {
                            sites::note_error("SponsorBlock", &e);
                            Value::Null
                        }
                    }))
                }
                ("ryd", Some(v)) if s.yt_ryd => Some(Box::new(move || match sites::fetch_ryd(&v) {
                    Ok(n) => n.map(Value::from).unwrap_or(Value::Null),
                    Err(e) => {
                        sites::note_error("Return YouTube Dislike", &e);
                        Value::Null
                    }
                })),
                ("da", _) if s.yt_dearrow => {
                    let ids: Vec<String> = msg["ids"].as_array().map(|a| a.iter().filter_map(|x| x.as_str()).filter(|x| sites::valid_video_id(x)).take(30).map(str::to_string).collect()).unwrap_or_default();
                    Some(Box::new(move || Value::Object(sites::fetch_dearrow(&ids))))
                }
                _ => None,
            }
        };
        let p = self.proxy.clone();
        std::thread::spawn(move || {
            let data = job.map(|f| f()).unwrap_or(Value::Null);
            send(&p, UserEvent::Anubis(id, format!("window.__ovnerYtReply&&window.__ovnerYtReply({q},{data})")));
        });
    }

    /// Tombol "Putar di pemutar ringan" di YouTube: buka video di mpv (yt-dlp + Deno + mpv
    /// diunduh sekali bila belum ada), kabar kemajuannya tampil di atas video.
    fn on_yt_mpv(&mut self, id: u64, url: &str, msg: &Value) {
        if !video::is_youtube(url) || !self.settings.borrow().yt_light_player {
            return;
        }
        let Some(v) = msg["v"].as_str().filter(|v| sites::valid_video_id(v)).map(str::to_string) else { return };
        let at = msg["at"].as_u64().unwrap_or(0).min(48 * 3600);
        let codec_hw = self.settings.borrow().codec_hw.clone();
        let en = self.lang == i18n::Lang::En;
        let p = self.proxy.clone();
        let toast = move |m: &str| send(&p, UserEvent::Anubis(id, format!("window.__ovnerYtReply&&window.__ovnerYtReply(0,{})", json!({ "toast": m }))));
        if sites::MPV_STARTING.swap(true, std::sync::atomic::Ordering::SeqCst) {
            toast(if en { "The light player is still starting…" } else { "Pemutar ringan masih disiapkan…" });
            return;
        }
        std::thread::spawn(move || {
            let last = std::cell::Cell::new(Instant::now().checked_sub(Duration::from_secs(5)).unwrap_or_else(Instant::now));
            let note = |m: &str| {
                // Kemajuan unduhan dilaporkan sangat sering: cukup 2x per detik ke halaman.
                if last.get().elapsed() >= Duration::from_millis(500) {
                    last.set(Instant::now());
                    toast(&format!("{}{m}", if en { "Preparing: " } else { "Menyiapkan: " }));
                }
            };
            let t0 = Instant::now();
            let r = video::launch_mpv(data_dir(), &v, at, &codec_hw, &note);
            sites::MPV_STARTING.store(false, std::sync::atomic::Ordering::SeqCst);
            let mut child = match r {
                Ok(c) => c,
                Err(e) => {
                    log(&format!("[youtube] pemutar ringan gagal: {e}"));
                    toast(&format!("{}{e}", if en { "Light player failed: " } else { "Pemutar ringan gagal: " }));
                    return;
                }
            };
            log(&format!("[youtube] pemutar ringan dibuka (mpv, mulai detik {at}, format {})", sites::mpv_format(&codec_hw)));
            toast(if en { "Opened in the light player (mpv)" } else { "Dibuka di pemutar ringan (mpv)" });
            // Galat mpv/yt-dlp (mis. video dibatasi usia) dibaca dari stderr untuk log.
            let mut tail: Vec<String> = Vec::new();
            if let Some(err) = child.stderr.take() {
                use std::io::BufRead;
                for line in std::io::BufReader::new(err).lines().map_while(Result::ok) {
                    let line: String = line.trim().chars().take(200).collect();
                    if !line.is_empty() {
                        tail.push(line);
                        if tail.len() > 4 {
                            tail.remove(0);
                        }
                    }
                }
            }
            let secs = t0.elapsed().as_secs();
            match child.wait() {
                Ok(st) if st.success() => log(&format!("[youtube] pemutar ringan ditutup setelah {secs} detik")),
                Ok(st) => {
                    let why = if tail.is_empty() { String::new() } else { format!(": {}", logging::redact_secrets(&tail.join(" | "))) };
                    log(&format!("[youtube] pemutar ringan berhenti dengan galat (kode {:?}, {secs} detik){why}", st.code()));
                    if secs < 30 {
                        toast(if en { "The light player stopped with an error (see the log)" } else { "Pemutar ringan berhenti karena galat (lihat log)" });
                    }
                }
                Err(e) => log(&format!("[youtube] pemutar ringan: {e}")),
            }
        });
    }

    /// Pesan dari halaman tab. `source` = alamat dokumen pengirim (None = dibuat Ovner sendiri).
    fn on_content(&mut self, id: u64, source: Option<&str>, body: &str) -> bool {
        let Some(i) = self.tab_index(id) else { return false };
        let Ok(msg) = serde_json::from_str::<Value>(body) else { return false };
        let current_url = self.tabs[i].webview.as_ref().and_then(|w| w.url().ok()).unwrap_or_default();
        let kind = msg["t"].as_str().unwrap_or("");
        if std::env::var_os("OVNER_DEBUG").is_some() {
            log(&format!("pesan tab {id}: {kind} ({} byte) url={current_url} dari={}", body.len(), source.unwrap_or("ovner")));
        }
        // Skrip Ovner hanya berjalan di bingkai utama, jadi pesan sah selalu datang dari dokumen
        // seasal dengan alamat tab. Pesan dari iframe situs lain (atau dari halaman lama yang
        // sudah ditinggalkan) ditolak: kalau tidak, iframe bisa meminta sandi situs induk atau
        // perintah halaman internal.
        if let Some(src) = source {
            if !same_origin(src, &current_url) {
                if std::env::var_os("OVNER_DEBUG").is_some() {
                    log(&format!("pesan tab {id} ditolak: {src} bukan asal {current_url}"));
                }
                return false;
            }
        }
        let internal = internal_page(&current_url).map(str::to_string);
        // Perintah halaman internal hanya diterima dari halaman internal.
        if internal.is_none() && !matches!(kind, "key" | "url" | "page" | "cos" | "pick" | "pw-query" | "pw-capture" | "pw-fill" | "anubis" | "paste" | "dirty" | "clean" | "video-dl" | "video-never" | "video-settings" | "codec-hw" | "page-lang" | "tr-req" | "tr-progress" | "tr-lang" | "tr-device" | "read-text" | "tr-sel" | "tr-copy" | "ai-page" | "yt-api" | "yt-mpv") {
            return false;
        }
        match kind {
            // Dekoder video GPU komputer ini (sekali per sesi) untuk mode codec "Otomatis".
            "codec-hw" => {
                if shields::CODEC_PROBED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    return false;
                }
                let b = |k: &str| match msg[k].as_bool() {
                    Some(true) => "1",
                    Some(false) => "0",
                    None => "?",
                };
                let v = format!("h264={};vp9={};av1={}", b("h264"), b("vp9"), b("av1"));
                log(&format!("dekoder video GPU: {v}"));
                let changed = {
                    let mut st = self.settings.borrow_mut();
                    let changed = st.codec_hw != v;
                    if changed {
                        st.codec_hw = v;
                        st.save(data_dir());
                    }
                    changed
                };
                if changed {
                    // Hasil pertama/berubah: tab YouTube berikutnya memakai pilihan baru; tab
                    // YouTube yang terbuka diperbarui lewat tombol "Terapkan" di panel codec.
                    if self.settings.borrow().yt_codec == "auto" {
                        self.codec_dirty = self.any_youtube_tab();
                    }
                    self.refresh_pages("settings");
                    self.last_render_key.clear();
                    self.render();
                }
            }
            // Tombol "Unduh video" di atas video halaman.
            "page-lang" => {
                let l: String = msg["l"].as_str().unwrap_or("").chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').take(12).collect();
                if !self.tabs[i].tr.on && self.tabs[i].page_lang != l {
                    self.tabs[i].page_lang = l;
                    if i == self.active {
                        self.render();
                    }
                }
            }
            "tr-req" => self.on_tr_req(i, &msg),
            "tr-sel" => {
                let text = msg["text"].as_str().unwrap_or("").to_string();
                let to: String = msg["to"].as_str().unwrap_or("auto").chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').take(10).collect();
                self.translate_selection_to(i, &text, Some(if to.is_empty() { "auto".into() } else { to }));
            }
            "tr-copy" => {
                let text: String = msg["text"].as_str().unwrap_or("").chars().take(20000).collect();
                if !text.is_empty() {
                    win::set_clipboard(&text);
                }
            }
            "tr-progress" => {
                let t = &mut self.tabs[i];
                if msg["n"].as_u64() == Some(t.tr.n) && t.tr.n > 0 {
                    if msg["restored"].as_bool() == Some(true) {
                        t.tr = TrState::default();
                    } else {
                        t.tr.done = msg["done"].as_u64().unwrap_or(0);
                        t.tr.total = msg["total"].as_u64().unwrap_or(0);
                        t.tr.busy = msg["busy"].as_bool().unwrap_or(false);
                        if let Some(e) = msg["error"].as_str().filter(|e| !e.is_empty()) {
                            t.tr.err = e.chars().take(200).collect();
                        }
                    }
                    if i == self.active {
                        self.render();
                    }
                }
            }
            "tr-lang" => {
                let l: String = msg["lang"].as_str().unwrap_or("").chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').take(12).collect();
                if msg["n"].as_u64() == Some(self.tabs[i].tr.n) && !l.is_empty() {
                    self.tabs[i].page_lang = l;
                    self.render();
                }
            }
            "tr-device" => {
                if msg["n"].as_u64() == Some(self.tabs[i].tr.n) {
                    self.tabs[i].tr.device = true;
                    log("[terjemah] memakai penerjemah offline bawaan Chromium (Translator API)");
                    self.render();
                }
            }
            "read-text" => self.on_read_text(i, &msg),
            "video-dl" => {
                if i != self.active {
                    self.activate(i);
                }
                // Alamat video yang sedang diputar (bukan blob:) ikut jadi calon unduhan.
                if let Some(src) = msg["src"].as_str().filter(|u| u.starts_with("http")) {
                    let referer = msg["frame"].as_str().filter(|u| u.starts_with("http")).or(msg["page"].as_str()).unwrap_or("").to_string();
                    let hit = win::MediaHit { url: src.chars().take(4000).collect(), kind: if src.contains(".m3u8") { "hls" } else { "file" }, mime: String::new(), len: 0, headers: vec![("Referer".into(), referer)] };
                    let id = self.tabs[i].id;
                    self.on_media_hit(id, hit);
                }
                // Alamat halaman saat ini (YouTube berpindah video tanpa memuat ulang).
                let page = msg["page"].as_str().filter(|u| u.starts_with("http")).map(str::to_string).unwrap_or(current_url.clone());
                self.open_video_dialog(&page);
            }
            "video-never" => {
                if let Some(h) = host_of(&current_url).map(|h| settings::norm_host(&h)) {
                    {
                        let mut st = self.settings.borrow_mut();
                        if !host_in(&st.video_button_never, &h) {
                            st.video_button_never.push(h.clone());
                        }
                        st.normalize();
                        st.save(data_dir());
                    }
                    log(&format!("tombol unduh video tidak ditampilkan lagi di {h}"));
                    self.refresh_pages("settings");
                }
            }
            "video-settings" => {
                let url = format!("{}#s-downloads", internal_url("settings"));
                self.open_tab(&url, true, false);
            }
            "anubis" => {
                // Tantangan anti-bot Anubis: hitung di thread latar dengan semua inti CPU.
                // Batasi jumlah pemecahan bersamaan: pesan ini bisa dikirim halaman mana pun,
                // dan tiap pemecahan memakai sampai 16 thread (halaman jahat bisa menghabiskan CPU).
                if ANUBIS_ACTIVE.fetch_add(1, std::sync::atomic::Ordering::AcqRel) >= 2 {
                    ANUBIS_ACTIVE.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
                    return false;
                }
                let data = msg["data"].as_str().unwrap_or("").to_string();
                let diff = msg["difficulty"].as_u64().unwrap_or(0) as u32;
                let p = self.proxy.clone();
                log(&format!("Anubis: tantangan kesulitan {diff} di {}", host_of(&current_url).unwrap_or_default()));
                std::thread::spawn(move || {
                    struct Done;
                    impl Drop for Done {
                        fn drop(&mut self) {
                            ANUBIS_ACTIVE.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
                        }
                    }
                    let _done = Done;
                    let t0 = Instant::now();
                    if let Some((hash, nonce)) = anubis::solve(&data, diff) {
                        log(&format!("Anubis: terpecahkan dalam {} ms (nonce {nonce})", t0.elapsed().as_millis()));
                        send(&p, UserEvent::Anubis(id, format!("window.__ovnerAnubis && __ovnerAnubis({:?}, {nonce})", hash)));
                    }
                });
            }
            "dirty" | "clean" => self.tabs[i].form_dirty = kind == "dirty",
            "ai-page" => self.on_ai_page(i, &current_url),
            "yt-api" => self.on_yt_api(id, &current_url, &msg),
            "yt-mpv" => self.on_yt_mpv(id, &current_url, &msg),
            "paste" => {
                // Paksa tempel (Alt+Shift+V): masukkan teks clipboard tanpa event paste,
                // sehingga situs yang melarang tempel tidak bisa menolaknya.
                // Pesan ini bisa dikirim halaman mana pun lewat chrome.webview.postMessage,
                // jadi clipboard hanya dibaca saat kombinasi tombolnya benar-benar ditekan.
                if !win::paste_hotkey_down() {
                    return false;
                }
                if let (Some(text), Some(wv)) = (win::read_clipboard(), &self.tabs[i].webview) {
                    let t = serde_json::to_string(&text).unwrap_or_default();
                    let _ = wv.evaluate_script(&format!("window.__ovnerForcePaste && __ovnerForcePaste({t})"));
                }
            }
            "key" => {
                let k = msg["k"].as_str().unwrap_or("");
                // Dari halaman: hanya saat tombol pintasannya benar-benar ditekan, supaya skrip
                // situs tidak bisa menutup tab atau membuka halaman Ovner sendiri. Pindah ke
                // kolom alamat/cari tidak berbahaya dan tetap diterima (F6 sering ditekan singkat).
                if source.is_some() && !matches!(k, "address" | "findbar") && !win::shortcut_key_down() {
                    return false;
                }
                if i == self.active {
                    return self.on_key(k);
                }
            }
            "url" => {
                if !current_url.is_empty() {
                    self.tabs[i].url = current_url;
                    self.render();
                }
            }
            "page" => {
                if current_url.is_empty() || !self.blocking_active_for(&current_url) || internal.is_some() {
                    return false;
                }
                let pr = self.blocker.borrow().page_resources(&current_url);
                self.tabs[i].cos_exceptions = pr.exceptions;
                self.tabs[i].generichide = pr.generichide;
                self.inject_css(i, &pr.css);
                if !pr.procedural.is_empty() {
                    // Aturan procedural (:has-text, :upward, :remove, ...) dijalankan content.js.
                    let list = format!("[{}]", pr.procedural.join(","));
                    if let Some(wv) = &self.tabs[i].webview {
                        let _ = wv.evaluate_script(&format!("window.__ovnerProc && __ovnerProc({list})"));
                    }
                }
            }
            "cos" => {
                if self.tabs[i].generichide || current_url.is_empty() || !self.blocking_active_for(&current_url) || internal.is_some() {
                    return false;
                }
                let strings = |v: &Value| -> Vec<String> {
                    v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default()
                };
                let (classes, ids) = (strings(&msg["c"]), strings(&msg["i"]));
                let css = self.blocker.borrow().generic_cosmetics(&classes, &ids, &self.tabs[i].cos_exceptions);
                self.inject_css(i, &css);
            }
            "go" => {
                let url = msg["text"].as_str().and_then(|text| to_url(text, &self.settings.borrow()));
                if let Some(url) = url {
                    self.navigate_active(&url, true);
                }
            }
            "pick" => {
                if let Some(sel) = msg["sel"].as_str() {
                    self.add_hide_rule(i, sel);
                }
            }
            // ---- Pengelola sandi: halaman web ----
            // Alamat selalu diambil dari WebView (bukan dari pesan), jadi situs hanya bisa
            // meminta login untuk dirinya sendiri.
            "pw-query" => {
                if !self.settings.borrow().password_manager || self.tabs[i].private {
                    return false;
                }
                let list: Vec<Value> = self.vault.for_url(&current_url).iter().map(|l| json!({"id": l.id, "user": l.username})).collect();
                if !list.is_empty() {
                    let auto = self.settings.borrow().password_autosignin && list.len() == 1;
                    if let Some(wv) = &self.tabs[i].webview {
                        let _ = wv.evaluate_script(&format!("window.__ovnerPw && __ovnerPw.offer({}, {auto})", Value::Array(list)));
                    }
                }
            }
            "pw-fill" => {
                let id = msg["id"].as_u64().unwrap_or(0);
                let found = self.vault.for_url(&current_url).iter().find(|l| l.id == id).map(|l| (l.username.clone(), l.password.clone()));
                if let Some((u, p)) = found {
                    self.vault.touch(id);
                    if let Some(wv) = &self.tabs[i].webview {
                        let args = json!([u, p]);
                        let _ = wv.evaluate_script(&format!("window.__ovnerPw && __ovnerPw.fill({}, {})", args[0], args[1]));
                    }
                }
            }
            "pw-capture" => {
                // Login dikirim lalu halaman langsung pindah (mis. SSO Infor → portal): alamat saat
                // pesan tiba sudah alamat baru. Pakai alamat halaman login yang dikirim content.js,
                // asalkan memang salah satu halaman yang baru saja dibuka tab ini.
                let claimed = msg["url"].as_str().unwrap_or("");
                let site = vault::site_of(claimed);
                let current_url = if !site.is_empty()
                    && (site == vault::site_of(&current_url) || self.tabs[i].recent_urls.iter().any(|u| vault::site_of(u) == site))
                {
                    claimed.to_string()
                } else {
                    current_url.clone()
                };
                if !self.settings.borrow().password_manager || self.tabs[i].private || !current_url.starts_with("http") {
                    return false;
                }
                let user = msg["user"].as_str().unwrap_or("").trim().to_string();
                let pass = msg["pass"].as_str().unwrap_or("").to_string();
                if let Some(update) = self.vault.offer_for(&current_url, &user, &pass) {
                    self.pw_offer = Some((current_url.clone(), user, pass, update));
                    self.last_render_key.clear();
                    self.render();
                }
            }
            // ---- Pengelola sandi: halaman ovner://passwords ----
            "pw-reveal" => {
                let id = msg["id"].as_u64().unwrap_or(0);
                if let (Some(l), Some(wv)) = (self.vault.get(id), &self.tabs[i].webview) {
                    let _ = wv.evaluate_script(&format!("window.ovnerReveal && ovnerReveal({id}, {})", Value::String(l.password.clone())));
                }
            }
            "pw-add" => {
                let url = to_url(msg["url"].as_str().unwrap_or(""), &self.settings.borrow()).unwrap_or_default();
                let (u, p) = (msg["user"].as_str().unwrap_or(""), msg["pass"].as_str().unwrap_or(""));
                if !vault::site_of(&url).is_empty() && !p.is_empty() {
                    self.vault.upsert(&url, u, p);
                }
                self.push_page_state(i);
            }
            "pw-edit" => {
                let s = |k: &str| msg[k].as_str().unwrap_or("").to_string();
                self.vault.edit(msg["id"].as_u64().unwrap_or(0), &s("user"), &s("pass"), &s("note"));
                self.push_page_state(i);
            }
            "pw-delete" => {
                self.vault.remove(msg["id"].as_u64().unwrap_or(0));
                self.push_page_state(i);
            }
            "pw-import-csv" => {
                let n = self.vault.import_csv(msg["csv"].as_str().unwrap_or(""));
                win::info(&tf(self.lang, "d.pw_imported", &[("n", &n.to_string())]));
                self.push_page_state(i);
            }
            "pw-export" => {
                if win::confirm(t(self.lang, "d.pw_export")) {
                    let csv = Value::String(self.vault.export_csv());
                    if let Some(wv) = &self.tabs[i].webview {
                        let _ = wv.evaluate_script(&format!("window.ovnerSave && ovnerSave('Ovner Passwords.csv', 'text/csv', {csv})"));
                    }
                }
            }
            "dl-open" | "dl-show" | "dl-remove" | "dl-delete" | "dl-cancel" | "dl-keep" | "dl-discard" | "dl-pause" | "dl-resume" | "video-sub-retry" | "video-sub-extract" => self.download_action(kind, msg["id"].as_u64().unwrap_or(0)),
            "dl-clear" => {
                if msg["files"].as_bool() == Some(true) {
                    for d in self.downloads.iter().filter(|d| d.state != "progress" && d.state != "paused") {
                        delete_download_files(&d.path);
                    }
                }
                self.downloads.retain(|d| d.state == "progress" || d.state == "paused");
                self.save_downloads();
                self.push_page_state(i);
            }
            "pw-clear" => {
                if win::confirm(t(self.lang, "d.pw_clear")) {
                    self.vault.clear();
                    self.push_page_state(i);
                }
            }
            "action" => {
                let name = msg["name"].as_str().unwrap_or("");
                if self.page_action(i, name) {
                    self.quit_requested = true;
                }
            }
            "allow-http" => {
                if let Some(u) = msg["url"].as_str().filter(|u| u.starts_with("http://")) {
                    *self.tabs[i].allow_http.borrow_mut() = Some(u.to_string());
                    if let Some(wv) = &self.tabs[i].webview {
                        let _ = wv.load_url(u);
                    }
                }
            }
            "preset" => {
                let name = msg["name"].as_str().unwrap_or("");
                let ok = self.settings.borrow_mut().apply_preset(name);
                if ok {
                    self.settings.borrow().save(data_dir());
                    log(&format!("preset: {name}"));
                    self.apply_all_settings();
                }
            }
            "import" => {
                let msg_text = self.import_bookmarks(msg["path"].as_str());
                win::info(&msg_text);
                self.push_page_state(i);
            }
            "setup-done" => {
                self.settings.borrow_mut().setup_done = true;
                self.settings.borrow().save(data_dir());
                let nt = self.newtab_url();
                self.tabs[i].url = nt.clone();
                if let Some(wv) = &self.tabs[i].webview {
                    let _ = wv.load_url(&nt);
                }
            }
            "page-ready" => self.push_page_state(i),
            "set" => {
                let key = msg["key"].as_str().unwrap_or("");
                // Kunci Azure Speech disimpan terenkripsi (DPAPI), tidak pernah apa adanya.
                let value = if key == "tts_azure_key" {
                    let plain = msg["value"].as_str().unwrap_or("").trim().to_string();
                    if plain.is_empty() {
                        json!("")
                    } else {
                        match win::protect(plain.as_bytes(), true) {
                            Some(enc) => json!(base64::Engine::encode(&base64::engine::general_purpose::STANDARD, enc)),
                            None => return false,
                        }
                    }
                } else {
                    msg["value"].clone()
                };
                if self.settings.borrow_mut().set(key, &value) {
                    self.settings.borrow().save(data_dir());
                    self.apply_setting_side_effects(key);
                } else {
                    log(&format!("pengaturan ditolak: {key}"));
                }
                self.push_page_state(i);
            }
            "restart" => return true,
            "check-update" => self.check_update_now(),
            "history-search" => {
                self.tabs[i].page_query = msg["q"].as_str().unwrap_or("").to_string();
                self.push_page_state(i);
            }
            "history-remove" => {
                self.store.remove_visits(msg["url"].as_str().unwrap_or(""));
                self.refresh_pages("history");
            }
            "history-clear" => {
                self.store.clear_history();
                self.store.flush();
                self.refresh_pages("history");
            }
            "bookmark-rename" => {
                self.store.rename_bookmark(msg["url"].as_str().unwrap_or(""), msg["title"].as_str().unwrap_or(""));
                self.refresh_pages("bookmarks");
                self.last_render_key.clear();
                self.render();
            }
            "bookmark-remove" => {
                self.store.remove_bookmark(msg["url"].as_str().unwrap_or(""));
                self.bookmarks_changed();
            }
            "bm-add" => {
                let s = |k: &str| msg[k].as_str().unwrap_or("").to_string();
                let url = to_url(&s("url"), &self.settings.borrow()).unwrap_or_default();
                self.store.add_bookmark(&s("title"), &url, &s("folder"));
                self.bookmarks_changed();
            }
            "bm-edit" => {
                let s = |k: &str| msg[k].as_str().unwrap_or("").to_string();
                let url = to_url(&s("newUrl"), &self.settings.borrow()).unwrap_or_default();
                self.store.edit_bookmark(&s("url"), &s("title"), &url, &s("folder"));
                self.bookmarks_changed();
            }
            "folder-add" => {
                self.store.add_folder(msg["path"].as_str().unwrap_or(""));
                self.bookmarks_changed();
            }
            "folder-rename" => {
                self.store.rename_folder(msg["path"].as_str().unwrap_or(""), msg["name"].as_str().unwrap_or(""));
                self.bookmarks_changed();
            }
            "folder-remove" => {
                self.store.remove_folder(msg["path"].as_str().unwrap_or(""));
                self.bookmarks_changed();
            }
            "bm-sort" => {
                self.store.sort_folder(msg["folder"].as_str().unwrap_or(""));
                self.bookmarks_changed();
            }
            "bm-move" => self.move_bookmark(&msg),
            "bm-import-html" => {
                let items = store::parse_bookmarks_html(msg["html"].as_str().unwrap_or(""));
                let n = self.store.add_bookmarks(&items);
                win::info(&tf(self.lang, "d.imported", &[("n", &n.to_string()), ("b", "HTML")]));
                self.bookmarks_changed();
            }
            "bm-export" => {
                let html = serde_json::to_string(&self.store.export_html()).unwrap_or_default();
                if let Some(wv) = &self.tabs[i].webview {
                    let _ = wv.evaluate_script(&format!("window.ovnerSave && ovnerSave('bookmarks.html', 'text/html', {html})"));
                }
            }
            "open" => {
                let url = msg["url"].as_str().unwrap_or("").to_string();
                if msg["newtab"].as_bool().unwrap_or(false) {
                    self.open_tab(&url, true, false);
                } else {
                    self.navigate_active(&url, false);
                }
            }
            "trim" => {
                self.trim_now();
                self.push_page_state(i);
            }
            "sleep-all" => {
                self.on_menu("sleep-all");
                self.push_page_state(i);
            }
            "session-save" => {
                let name = msg["name"].as_str().unwrap_or("").trim().chars().take(80).collect::<String>();
                let tabs: Vec<SessionTab> = self
                    .tabs
                    .iter()
                    .filter(|t| !t.private && !is_newtab(&t.url) && internal_page(&t.url).is_none())
                    .map(|t| SessionTab { url: t.url.clone(), title: t.title.clone() })
                    .collect();
                if !tabs.is_empty() {
                    let saved = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
                    let name = if name.is_empty() { format!("{} {}", t(self.lang, "p.session_name"), self.sessions.len() + 1) } else { name };
                    self.sessions.insert(0, SavedSession { name, saved, tabs, list: false });
                    self.tab_stats.sessions_saved += 1;
                    self.save_sessions();
                    self.save_tab_stats();
                }
                self.push_page_state(i);
            }
            "session-open" | "session-replace" => {
                if let Some(sess) = msg["idx"].as_u64().and_then(|k| self.sessions.get(k as usize)).cloned() {
                    if kind == "session-replace" {
                        // Seperti "Clear the Deck": tab lain ditutup, lalu sesi dibuka.
                        self.close_other_tabs(i);
                    }
                    // Tab sesi dibuka tidur (dimuat saat diklik) supaya hemat RAM.
                    for st in &sess.tabs {
                        let t = self.new_tab_struct(&st.url, &st.title, false);
                        self.tabs.push(t);
                    }
                    self.tab_stats.restored += sess.tabs.len() as u64;
                    self.save_tab_stats();
                    // Daftar tab (OneTab): kelompok yang sudah dibuka semua dihapus dari daftar.
                    if sess.list && self.settings.borrow().list_remove_on_open {
                        if let Some(k) = msg["idx"].as_u64().map(|k| k as usize).filter(|k| *k < self.sessions.len()) {
                            self.sessions.remove(k);
                            self.save_sessions();
                        }
                    }
                    self.render();
                    self.save_session();
                }
                if let Some(k) = self.tabs.iter().position(|t| internal_page(&t.url) == Some("sessions")) {
                    self.push_page_state(k);
                }
            }
            // Satu item di daftar/sesi diklik: buka sebagai tab (langsung dimuat dan ditampilkan).
            "session-item" => {
                let (k, n) = (msg["idx"].as_u64().unwrap_or(u64::MAX) as usize, msg["item"].as_u64().unwrap_or(u64::MAX) as usize);
                if let Some(st) = self.sessions.get(k).and_then(|x| x.tabs.get(n)).cloned() {
                    if self.sessions[k].list && self.settings.borrow().list_remove_on_open {
                        self.sessions[k].tabs.remove(n);
                        if self.sessions[k].tabs.is_empty() {
                            self.sessions.remove(k);
                        }
                        self.save_sessions();
                    }
                    self.tab_stats.restored += 1;
                    self.save_tab_stats();
                    self.open_tab(&st.url, true, false);
                }
                if let Some(k) = self.tabs.iter().position(|t| internal_page(&t.url) == Some("sessions")) {
                    self.push_page_state(k);
                }
            }
            "session-delete" => {
                if let Some(k) = msg["idx"].as_u64().map(|k| k as usize).filter(|k| *k < self.sessions.len()) {
                    self.sessions.remove(k);
                    self.save_sessions();
                }
                self.push_page_state(i);
            }
            "session-rename" => {
                let name = msg["name"].as_str().unwrap_or("").trim().chars().take(80).collect::<String>();
                if let Some(sess) = msg["idx"].as_u64().and_then(|k| self.sessions.get_mut(k as usize)) {
                    if !name.is_empty() {
                        sess.name = name;
                    }
                }
                self.save_sessions();
                self.push_page_state(i);
            }
            "close-duplicates" => {
                self.close_duplicates();
                if let Some(k) = self.tabs.iter().position(|t| internal_page(&t.url) == Some("sessions")) {
                    self.push_page_state(k);
                }
            }
            "reopen-closed" => {
                if let Some(u) = msg["url"].as_str().map(str::to_string) {
                    self.closed.retain(|c| c != &u);
                    self.open_tab(&u, false, false);
                    self.push_page_state(i);
                }
            }
            "tab-sleep" | "tab-close" => {
                // Tab bisa berada di jendela lain (Task Manager menampilkan semua jendela).
                let back = self.win_no;
                if let Some(no) = msg["id"].as_u64().and_then(|id| self.win_of_tab(id)) {
                    self.switch_to(no);
                }
                if let Some(j) = msg["id"].as_u64().and_then(|id| self.tab_index(id)) {
                    if kind == "tab-sleep" {
                        self.sleep_why = "diminta (menu tab)".into();
                        self.sleep_tab(j);
                    } else if j != self.active {
                        self.close_tab(j);
                    }
                    self.render();
                }
                self.switch_to(back);
                self.refresh_pages("tasks");
            }
            _ => {}
        }
        false
    }

    /// Mengembalikan true bila Ovner harus dibuka ulang (update).
    fn on_key(&mut self, k: &str) -> bool {
        let n = self.tabs.len();
        match k {
            "newtab" => self.open_tab("", true, false),
            "private" => self.open_tab("", true, true),
            "newwindow" => self.new_window("", false),
            "close" => self.close_tab(self.active),
            "reopen" => {
                if let Some(u) = self.closed.pop() {
                    self.open_tab(&u, true, false);
                }
            }
            "address" => self.focus_address(),
            "home" => {
                self.on_menu("home");
            }
            "source" => self.view_source(self.active),
            "read" => {
                if self.reading.is_some() {
                    let _ = self.toolbar.evaluate_script("window.ovner && ovner.readerToggle && ovner.readerToggle()");
                } else {
                    self.start_read(self.active, false);
                }
            }
            "nexttab" if n > 0 => self.activate((self.active + 1) % n),
            "prevtab" if n > 0 => self.activate((self.active + n - 1) % n),
            "reload" => {
                if let Some(wv) = self.active_webview() {
                    let _ = wv.reload();
                }
            }
            "findbar" => {
                self.find_open = true;
                self.render();
                let _ = self.toolbar.focus();
                let _ = self.toolbar.evaluate_script("window.ovner && ovner.focusFind()");
            }
            "find-close" => {
                self.find_open = false;
                self.render();
                if let Some(wv) = self.active_webview() {
                    let _ = wv.focus();
                }
            }
            "bookmark" | "history" | "downloads" | "print" | "tasks" => {
                let _ = self.on_menu(k);
            }
            k if k.starts_with("tab") => {
                if let Ok(d) = k[3..].parse::<usize>() {
                    // Ctrl+9 = tab terakhir, seperti Chrome.
                    let idx = if d == 9 { n.saturating_sub(1) } else { d - 1 };
                    if idx < n {
                        self.activate(idx);
                    }
                }
            }
            _ => {}
        }
        false
    }

    // ---- pesan dari toolbar --------------------------------------------------

    fn on_toolbar(&mut self, body: &str) -> bool {
        let Ok(msg) = serde_json::from_str::<Value>(body) else { return false };
        let id = msg["id"].as_u64().unwrap_or(0);
        let cmd = msg["cmd"].as_str().unwrap_or("").to_string();
        match cmd.as_str() {
            "ready" => {
                self.toolbar_ready = true;
                self.last_render_key.clear();
                self.render();
            }
            "height" => {
                if let Some(h) = msg["h"].as_f64() {
                    self.set_toolbar_height(h, msg["over"].as_f64().unwrap_or(0.0));
                    let rects: Vec<(f64, f64, f64, f64)> = msg["rects"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|r| {
                            let a = r.as_array()?;
                            Some((a.first()?.as_f64()?, a.get(1)?.as_f64()?, a.get(2)?.as_f64()?, a.get(3)?.as_f64()?))
                        })
                        .collect();
                    self.clip_toolbar(&rects);
                }
            }
            "dl-open" | "dl-show" | "dl-cancel" | "dl-keep" | "dl-discard" | "dl-remove" | "dl-delete" | "dl-pause" | "dl-resume" | "video-sub-retry" | "video-sub-extract" => self.download_action(&cmd, id),
            "dl-toggle" => {
                self.dl_bubble = !self.dl_bubble;
                self.last_render_key.clear();
                self.render();
            }
            "dl-all" => {
                self.dl_bubble = false;
                self.open_internal("downloads");
            }
            "go" => {
                let url = to_url(msg["text"].as_str().unwrap_or(""), &self.search_settings());
                if let Some(url) = url {
                    if msg["newtab"].as_bool().unwrap_or(false) {
                        self.open_tab(&url, true, false);
                    } else {
                        self.navigate_active(&url, true);
                    }
                }
            }
            "suggest" => {
                let text = msg["text"].as_str().unwrap_or("");
                let list: Vec<Value> = if self.settings.borrow().address_suggestions {
                    self.store.suggest(text, 6).into_iter().map(|(t, u, bm)| json!({"title": t, "url": u, "bm": bm})).collect()
                } else {
                    Vec::new()
                };
                let bang = shields::expand_bang(text, &self.settings.borrow());
                let st = json!({"text": text, "items": list, "bang": bang});
                let _ = self.toolbar.evaluate_script(&format!("window.ovner && ovner.suggestions({st})"));
            }
            "shield-scripts" => self.toggle_site("scripts"),
            "shield-fp" => self.toggle_site("fp"),
            "bm-save" => {
                if let Some((u, _)) = self.bm_edit.take() {
                    let title = msg["title"].as_str().unwrap_or("").to_string();
                    let folder = msg["folder"].as_str().unwrap_or("").to_string();
                    let from = self.bm_edit_from.take();
                    let cur = self.store.bookmarks.iter().find(|b| b.url == u && from.as_deref().is_none_or(|f| b.folder == f)).map(|b| b.folder.clone());
                    if let Some(cur) = cur {
                        if cur != folder {
                            self.store.relocate(Some(&u), Some(&cur), None, &folder, None, None, false);
                        }
                    }
                    self.store.rename_bookmark_in(&u, &folder, &title);
                    // Alamat bisa diubah juga (ditulis tanpa https:// pun diterima).
                    let typed = msg["url"].as_str().unwrap_or("").trim().to_string();
                    if !typed.is_empty() && typed != u {
                        if let Some(nu) = to_url(&typed, &self.settings.borrow()) {
                            self.store.set_url_in(&u, &folder, &nu);
                        }
                    }
                    self.last_bm_folder = folder;
                    self.bookmarks_changed();
                }
            }
            "bm-remove" => {
                if let Some((u, _)) = self.bm_edit.take() {
                    self.store.remove_bookmark(&u);
                    self.bookmarks_changed();
                }
            }
            "bm-close" => {
                if self.bm_edit.take().is_some() {
                    self.last_render_key.clear();
                    self.render();
                }
            }
            "bm-move" => {
                self.move_bookmark(&msg);
            }
            // Menu klik kanan bookmark di bilah/menu folder: Edit, Potong/Salin/Tempel, Hapus.
            "copy-text" => win::set_clipboard(msg["text"].as_str().unwrap_or("")),
            "bm-edit-open" => {
                let url = msg["url"].as_str().unwrap_or("").to_string();
                if !url.is_empty() {
                    self.bm_edit_from = msg["from"].as_str().map(str::to_string);
                    self.bm_edit = Some((url, false));
                    self.dl_bubble = false;
                    self.last_render_key.clear();
                    self.render();
                }
            }
            "bm-folder-rename" => {
                self.store.rename_folder(msg["path"].as_str().unwrap_or(""), msg["name"].as_str().unwrap_or(""));
                self.bookmarks_changed();
            }
            "bm-delete" => {
                let g = |k: &str| msg[k].as_str().unwrap_or("").to_string();
                if !g("url").is_empty() {
                    self.store.remove_bookmark_in(&g("url"), &g("from"));
                    self.bookmarks_changed();
                } else if !g("folder").is_empty() {
                    let f = g("folder");
                    let n = self.store.bookmarks.iter().filter(|b| b.folder == f || b.folder.starts_with(&format!("{f}/"))).count();
                    let name = f.rsplit('/').next().unwrap_or(&f).to_string();
                    if n == 0 || win::confirm(&tf(self.lang, "d.bm_folder_del", &[("f", &name), ("n", &n.to_string())])) {
                        self.store.remove_folder(&f);
                        self.bookmarks_changed();
                    }
                }
            }
            "bm-paste" => {
                let g = |k: &str| msg[k].as_str().filter(|v| !v.is_empty());
                let copy = msg["mode"] == "copy";
                self.store.relocate(g("url"), g("from"), g("folder"), msg["dest"].as_str().unwrap_or(""), g("beforeUrl"), g("beforeFolder"), copy);
                self.bookmarks_changed();
            }
            "video-open" => self.open_video_dialog(""),
            "video-lookup" => {
                let url = msg["url"].as_str().unwrap_or("").trim().to_string();
                if url.starts_with("http") {
                    self.video_req += 1;
                    self.video_win = self.win_no;
                    self.lookup_video(&url);
                }
            }
            "video-browse" => {
                let start = msg["dir"].as_str().unwrap_or("").to_string();
                #[cfg(windows)]
                let owner = {
                    use tao::platform::windows::WindowExtWindows;
                    Some(self.window.hwnd() as isize)
                };
                #[cfg(not(windows))]
                let owner = None;
                if let Some(dir) = win::pick_folder(owner, t(self.lang, "d.video_folder"), Path::new(&start)) {
                    post_page(&self.toolbar, "videoDlg", &json!({"dir": dir.display().to_string()}).to_string(), "window.ovner && ovner.videoDlg");
                }
            }
            "video-start" => {
                let spec = video::Spec {
                    page: msg["url"].as_str().unwrap_or("").trim().to_string(),
                    key: msg["key"].as_str().unwrap_or("v:best").to_string(),
                    dir: msg["dir"].as_str().unwrap_or("").trim().to_string(),
                    name: video::safe_name(msg["name"].as_str().unwrap_or("video")),
                    sub: msg["sub"].as_str().unwrap_or("").to_string(),
                    embed: msg["embed"].as_bool().unwrap_or(false),
                    sub_auto: msg["subAuto"].as_bool().unwrap_or(false),
                    keep_srt: msg["srt"].as_bool().unwrap_or(false),
                    fmt: msg["fmt"].as_str().unwrap_or("").chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '_')).collect(),
                    page_srt: String::new(),
                    source: String::new(),
                    headers: Vec::new(),
                };
                // Stream yang tertangkap di halaman (dipilih saat penelusuran): header disimpan
                // Ovner sendiri, tidak lewat toolbar.
                let mut spec = spec;
                if let Some(src) = msg["source"].as_str().filter(|x| !x.is_empty()) {
                    if let Some(h) = self.video_alt.get(src) {
                        spec.source = src.to_string();
                        spec.headers = h.clone();
                    }
                }
                if spec.page.starts_with("http") && !spec.dir.is_empty() {
                    self.start_video_spec(spec, msg["later"].as_bool().unwrap_or(false));
                }
            }
            "dark-site" => {
                if let Some(h) = self.active_site() {
                    let v = msg["v"].as_str().unwrap_or("default").to_string();
                    self.set_dark_site(&h, &v);
                }
            }
            "dark-set" => {
                let key = msg["key"].as_str().unwrap_or("");
                if ["dark_mode", "dark_engine", "dark_brightness", "dark_contrast", "dark_sepia", "dark_grayscale"].contains(&key) {
                    let ok = self.settings.borrow_mut().set(key, &msg["value"]);
                    if ok {
                        self.settings.borrow().save(data_dir());
                        self.apply_dark_live();
                        self.refresh_pages("settings");
                        self.last_render_key.clear();
                        self.render();
                    }
                }
            }
            // ---- Panel codec YouTube (seperti popup enhanced-h264ify) ----
            "codec-set" => {
                let key = msg["key"].as_str().unwrap_or("");
                let allowed = ["yt_codec", "yt_block_av1", "yt_block_vp9", "yt_block_vp8", "yt_block_h264", "yt_block_60fps", "yt_block_opus", "yt_block_aac", "yt_no_loudness"];
                if allowed.contains(&key) {
                    let before = self.settings.borrow().yt_codec_blocks();
                    let ln = self.settings.borrow().yt_no_loudness;
                    if self.settings.borrow_mut().set(key, &msg["value"]) {
                        self.settings.borrow().save(data_dir());
                        let changed = {
                            let s = self.settings.borrow();
                            s.yt_codec_blocks() != before || s.yt_no_loudness != ln
                        };
                        if changed {
                            self.codec_dirty = self.any_youtube_tab();
                        }
                        self.refresh_pages("settings");
                        self.last_render_key.clear();
                        self.render();
                    }
                }
            }
            "codec-apply" => {
                self.apply_codec();
                self.last_render_key.clear();
                self.render();
            }
            "codec-now" => self.query_codec_now(),
            // ---- Tombol tidur/daftar tab ----
            "sleep-all" => {
                let _ = self.on_menu("sleep-all");
            }
            "tablist-move" => self.move_to_list(msg["all"].as_bool().unwrap_or(false)),
            "tablist-open" => self.open_internal("sessions"),
            // ---- Pemberitahuan tab membengkak ----
            "mem-reload" => {
                if let Some((id, _)) = self.mem_note.take() {
                    if let Some(j) = self.tab_index(id) {
                        log(&format!("tab membengkak dimuat ulang di proses baru: {}", display_url(&self.tabs[j].url)));
                        self.rebuild_tab(j);
                    }
                }
                self.last_render_key.clear();
                self.render();
            }
            "mem-dismiss" => {
                self.mem_note = None;
                self.last_render_key.clear();
                self.render();
            }
            "pick" => {
                let _ = self.on_menu("pick");
            }
            "split-swap" => {
                if let Some(p) = self.split.and_then(|id| self.tab_index(id)) {
                    self.activate(p);
                }
            }
            "split-close" => self.stop_split(),
            "pw-save" => {
                if let Some((url, u, p, _)) = self.pw_offer.take() {
                    self.vault.upsert(&url, &u, &p);
                    self.refresh_pages("passwords");
                }
                self.last_render_key.clear();
                self.render();
            }
            "pw-never" => {
                if let Some((url, ..)) = self.pw_offer.take() {
                    self.vault.add_never(&url);
                }
                self.last_render_key.clear();
                self.render();
            }
            // ---- ekstensi Chrome ----
            "ext-install" | "ext-save" => {
                let id = msg["id"].as_str().unwrap_or("").to_string();
                self.ext_install(&id, None, cmd == "ext-save");
            }
            "ext-folder" => {
                let dir = msg["dir"].as_str().unwrap_or("").to_string();
                if self.ext_infos.iter().any(|i| i.dir == dir) {
                    win::open_folder(Path::new(&dir));
                }
            }
            "ext-open" => {
                let id = msg["id"].as_str().unwrap_or("").to_string();
                self.ext_open(&id);
            }
            "ext-close" => self.ext_close(),
            "ext-remove" => {
                let dir = msg["dir"].as_str().unwrap_or("").to_string();
                self.ext_remove(&dir);
            }
            "ext-restart" => return true,
            // ---- terjemahan, baca keras, kode QR, perekam masalah ----
            "tr-start" => {
                let to = msg["to"].as_str().map(|x| x.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').take(8).collect::<String>());
                self.start_translate(self.active, to);
            }
            "tr-restore" => self.restore_translate(self.active),
            "tr-settings" | "read-settings" => {
                let url = format!("{}#s-read", internal_url("settings"));
                self.open_tab(&url, true, false);
            }
            "read-start" => self.start_read(self.active, false),
            "read-mark" | "read-stop" | "tts" | "tts-voices" | "tts-set" => self.on_reader_cmd(&cmd, &msg),
            "qr-save" => {
                let b64 = msg["png"].as_str().unwrap_or("").trim_start_matches("data:image/png;base64,");
                if let Ok(bytes) = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, b64) {
                    let url = msg["url"].as_str().unwrap_or("").to_string();
                    let host = host_of(&url).unwrap_or_else(|| "halaman".into());
                    self.save_file_download(&format!("{} {host}.png", if self.lang.code() == "en" { "QR code" } else { "Kode QR" }), &bytes, &url);
                }
            }
            "shield-rec-stop" => {
                self.on_menu("shield-record");
            }
            "media-list" => {
                // Daftar media terdeteksi untuk panel video toolbar.
                let list: Vec<Value> = self.media_candidates(self.active, "").iter().map(|m| json!({"url": m.url, "kind": m.kind, "len": m.len})).collect();
                post_page(&self.toolbar, "mediaList", &Value::Array(list).to_string(), "window.ovner && ovner.mediaList");
            }
            "bubble-close" => {
                self.pw_offer = None;
                self.dl_bubble = false;
                self.last_render_key.clear();
                self.render();
            }
            "open" => {
                let url = msg["url"].as_str().unwrap_or("").to_string();
                if msg["newtab"].as_bool().unwrap_or(false) {
                    self.open_tab(&url, true, false);
                } else {
                    self.navigate_active(&url, false);
                }
            }
            "newtab" => self.open_tab("", true, false),
            "bm-folder" => {
                let f = msg["folder"].as_str().unwrap_or("").to_string();
                self.show_bookmark_folder(&f, msg["x"].as_f64().unwrap_or(0.0), msg["y"].as_f64().unwrap_or(self.toolbar_h));
            }
            "bm-more" => {
                self.show_bookmark_overflow(&msg["items"], msg["x"].as_f64().unwrap_or(0.0), msg["y"].as_f64().unwrap_or(self.toolbar_h));
            }
            "activate" => {
                if let Some(i) = self.tab_index(id) {
                    self.activate(i);
                }
            }
            "tab-detach" => {
                // Tab ditarik keluar dari daftar tab: dijatuhkan di baris tab jendela Ovner lain
                // → gabung ke sana; di tempat lain → jendela baru di titik itu.
                if let Some(i) = self.tab_index(id) {
                    let pos = msg["x"].as_f64().zip(msg["y"].as_f64());
                    match pos.and_then(|(x, y)| self.window_at(x, y)) {
                        Some(no) => self.move_tab_to_window(i, no, pos.unwrap_or_default()),
                        None => self.detach_tab(i, pos),
                    }
                }
            }
            "tab-move" => {
                // Tab diseret ke posisi lain di baris tab / bilah samping.
                if let Some(from) = self.tab_index(id) {
                    let to = (msg["to"].as_u64().unwrap_or(from as u64) as usize).min(self.tabs.len().saturating_sub(1));
                    if to != from {
                        let active_id = self.tabs.get(self.active).map(|t| t.id);
                        let t = self.tabs.remove(from);
                        self.tabs.insert(to, t);
                        if let Some(a) = active_id.and_then(|a| self.tab_index(a)) {
                            self.active = a;
                        }
                        self.save_session();
                    }
                    self.last_render_key.clear();
                    self.render();
                }
            }
            "close" => {
                if let Some(i) = self.tab_index(id) {
                    self.close_tab(i);
                }
            }
            "back" => {
                if let Some(wv) = self.active_webview() {
                    #[cfg(windows)]
                    netfilter::go_back(wv);
                    #[cfg(not(windows))]
                    let _ = wv.evaluate_script("history.back()");
                }
            }
            "forward" => {
                if let Some(wv) = self.active_webview() {
                    #[cfg(windows)]
                    netfilter::go_forward(wv);
                    #[cfg(not(windows))]
                    let _ = wv.evaluate_script("history.forward()");
                }
            }
            "reload" => {
                if let Some(wv) = self.active_webview() {
                    let _ = wv.reload();
                }
            }
            "stop" => {
                if let Some(wv) = self.active_webview() {
                    #[cfg(windows)]
                    netfilter::stop(wv);
                    #[cfg(not(windows))]
                    let _ = wv.evaluate_script("window.stop()");
                }
            }
            "home" => {
                self.on_menu("home");
            }
            "bookmark" => {
                self.on_menu("bookmark");
            }
            "focus-page" => {
                if let Some(wv) = self.active_webview() {
                    let _ = wv.focus();
                }
            }
            "shield" => {
                let x = msg["x"].as_f64().unwrap_or(0.0);
                let y = msg["y"].as_f64().unwrap_or(self.toolbar_h);
                self.show_shield_menu(x, y);
            }
            "find" => {
                let text = msg["text"].as_str().unwrap_or("");
                let back = msg["back"].as_bool().unwrap_or(false);
                let fresh = msg["fresh"].as_bool().unwrap_or(false);
                if let Some(wv) = self.active_webview() {
                    let js = format!(
                        "(function(q){{if(!q)return;{}window.find(q,false,{back},true,false,true,false);}})({})",
                        if fresh { "var s=getSelection();if(s.rangeCount){var r=s.getRangeAt(0);r.collapse(true);s.removeAllRanges();s.addRange(r);}" } else { "" },
                        serde_json::to_string(text).unwrap_or_default()
                    );
                    let _ = wv.evaluate_script(&js);
                }
            }
            "find-close" => return self.on_key("find-close"),
            "key" => return self.on_key(msg["k"].as_str().unwrap_or("")),
            "menu" => {
                let x = msg["x"].as_f64().unwrap_or(0.0);
                let y = msg["y"].as_f64().unwrap_or(self.toolbar_h);
                self.show_menu(false, x, y);
            }
            "tabmenu" => {
                self.menu_tab = Some(id);
                let dy = if msg["side"].as_bool().unwrap_or(false) { self.toolbar_h } else { 0.0 };
                self.show_menu(true, msg["x"].as_f64().unwrap_or(0.0), msg["y"].as_f64().unwrap_or(0.0) + dy);
            }
            "restart" => return true,
            _ => {}
        }
        false
    }

    /// Setelan untuk mencari dari kolom alamat: tab privat bisa memakai mesin pencari lain.
    fn search_settings(&self) -> Settings {
        let mut s = self.settings.borrow().clone();
        let private = self.tabs.get(self.active).is_some_and(|t| t.private);
        if private && !s.private_search_engine.trim().is_empty() {
            s.search_engine = s.private_search_engine.clone();
        }
        s
    }

    /// Identitas baru: semua tab ditutup, data penjelajahan dihapus, mulai dari tab kosong.
    fn new_identity(&mut self) {
        self.split = None;
        self.closed.clear();
        let tabs = std::mem::take(&mut self.tabs);
        drop(tabs);
        self.store.clear_history();
        self.store.flush();
        self.session_key = shields::session_key();
        self.script_gen += 1;
        self.active = 0;
        self.open_tab("", true, false);
        // Toolbar memakai profil yang sama dengan tab biasa.
        let _ = self.toolbar.clear_all_browsing_data();
        let _ = std::fs::remove_file(data_dir().join("session.json"));
        log("identitas baru");
        self.last_render_key.clear();
        self.render();
    }

    /// Panel Shields: menu kecil dengan sakelar untuk situs di tab aktif.
    fn show_shield_menu(&self, x: f64, y: f64) {
        let Some(host) = self.tabs.get(self.active).filter(|t| internal_page(&t.url).is_none()).and_then(|t| host_of(&t.url)) else { return };
        let s = self.settings.borrow();
        let site = settings::norm_host(&host);
        let lang = self.lang;
        let blocked = self.tabs[self.active].blocked.get();
        let m = Menu::new();
        let head = MenuItem::with_id("shield-none", tf(lang, "sh.title", &[("h", &site)]), false, None);
        let count = MenuItem::with_id("shield-none2", tf(lang, "sh.blocked", &[("n", &blocked.to_string())]), false, None);
        let ads = CheckMenuItem::with_id("shield-ads", t(lang, "sh.ads"), s.block_ads, s.block_ads && !s.is_exception(&host), None);
        let scripts = CheckMenuItem::with_id("shield-scripts", t(lang, "sh.scripts"), true, host_in(&s.script_blocked, &host), None);
        let fp = CheckMenuItem::with_id("shield-fp", t(lang, "sh.fp"), s.farbling != "off", s.farbling_for(&host) != "off", None);
        let pick = MenuItem::with_id("pick", t(lang, "sh.pick"), true, None);
        let level = s.security_level.clone();
        let allow_js = CheckMenuItem::with_id("shield-allow-js", t(lang, "sh.allow_js"), level != "standard", host_in(&s.script_allowed, &host), None);
        let more = MenuItem::with_id("shield-settings", t(lang, "sh.settings"), true, None);
        let dark = CheckMenuItem::with_id("shield-dark", t(lang, "sh.dark"), true, s.dark_for(&site, shields::system_dark()).is_some(), None);
        let copy = CheckMenuItem::with_id("shield-copy", t(lang, "sh.copy"), !s.allow_copy_all, s.allow_copy_for(&site), None);
        let nosleep = CheckMenuItem::with_id("shield-nosleep", t(lang, "sh.nosleep"), true, host_in(&s.sleep_never_sites, &site), None);
        drop(s);
        let _ = m.append_items(&[&head, &count, &PredefinedMenuItem::separator(), &ads, &scripts, &fp]);
        if level != "standard" {
            let _ = m.append(&allow_js);
        }
        let clear = MenuItem::with_id("shield-clear-site", t(lang, "sh.clear_site"), true, None);
        // Rekam: "Mulai" bila belum ada tab yang direkam, "Selesai" (dari tab mana pun) bila sedang merekam.
        let recording = self.tabs.iter().any(|t| t.recording);
        let rec = MenuItem::with_id(
            "shield-record",
            if recording { tf(lang, "sh.record_stop", &[("n", &self.problems.len().to_string())]) } else { t(lang, "sh.record").to_string() },
            true,
            None,
        );
        let _ = m.append_items(&[&PredefinedMenuItem::separator(), &dark, &copy, &nosleep, &clear, &rec]);
        let _ = m.append_items(&[&PredefinedMenuItem::separator(), &pick, &more]);
        #[cfg(windows)]
        {
            use tao::platform::windows::WindowExtWindows;
            use tray_icon::menu::ContextMenu;
            let pos = tray_icon::dpi::Position::Logical(tray_icon::dpi::LogicalPosition::new(x, y));
            unsafe {
                self.menu_win.set(self.win_no);
                m.show_context_menu_for_hwnd(self.window.hwnd() as isize, Some(pos));
            }
        }
        #[cfg(not(windows))]
        {
            let _ = (x, y, m);
        }
    }

    /// Tampilkan menu sementara di posisi (x, y) toolbar.
    fn popup(&self, m: &Menu, x: f64, y: f64) {
        #[cfg(windows)]
        {
            use tao::platform::windows::WindowExtWindows;
            use tray_icon::menu::ContextMenu;
            let pos = tray_icon::dpi::Position::Logical(tray_icon::dpi::LogicalPosition::new(x, y));
            unsafe {
                self.menu_win.set(self.win_no);
                m.show_context_menu_for_hwnd(self.window.hwnd() as isize, Some(pos));
            }
        }
        #[cfg(not(windows))]
        {
            let _ = (m, x, y);
        }
    }

    /// Isi akar bilah bookmark (bookmark dan folder tingkat pertama sesuai urutan), lalu
    /// "Bookmark lain".
    fn fill_bookmark_root(&self, push: &mut dyn FnMut(&dyn IsMenuItem)) {
        let mut seen: Vec<String> = Vec::new();
        for (i, b) in self.store.bookmarks.iter().enumerate() {
            if b.folder.is_empty() {
                push(&MenuItem::with_id(format!("bmo:{i}"), menu_label(&b.title), true, None));
                continue;
            }
            let top = b.folder.split('/').next().unwrap_or("").to_string();
            if top == "@other" || seen.contains(&top) {
                continue;
            }
            seen.push(top.clone());
            let sm = Submenu::new(menu_label(&top), true);
            self.fill_bookmark_folder(&top, &mut |it| {
                let _ = sm.append(it);
            });
            push(&sm);
        }
        for f in self.store.all_folders() {
            if !f.contains('/') && f != "@other" && !seen.contains(&f) {
                push(&Submenu::new(menu_label(&f), true));
            }
        }
        if self.store.bookmarks.iter().any(|b| b.folder == "@other" || b.folder.starts_with("@other/")) {
            let sm = Submenu::new(menu_label(&self.folder_label("@other")), true);
            self.fill_bookmark_folder("@other", &mut |it| {
                let _ = sm.append(it);
            });
            push(&sm);
        }
    }

    /// Isi satu folder bookmark: subfolder sebagai submenu, lalu bookmark-nya.
    fn fill_bookmark_folder(&self, path: &str, push: &mut dyn FnMut(&dyn IsMenuItem)) {
        let prefix = format!("{path}/");
        let mut subs: Vec<String> = Vec::new();
        for b in &self.store.bookmarks {
            if let Some(rest) = b.folder.strip_prefix(&prefix) {
                let name = rest.split('/').next().unwrap_or("").to_string();
                if !subs.contains(&name) {
                    subs.push(name);
                }
            }
        }
        for name in subs {
            let sm = Submenu::new(menu_label(&name), true);
            self.fill_bookmark_folder(&format!("{prefix}{name}"), &mut |it| {
                let _ = sm.append(it);
            });
            push(&sm);
        }
        for (i, b) in self.store.bookmarks.iter().enumerate().filter(|(_, b)| b.folder == path) {
            let item = MenuItem::with_id(format!("bmo:{i}"), menu_label(&b.title), true, None);
            push(&item);
        }
    }

    fn folder_label(&self, folder: &str) -> String {
        if folder == "@other" {
            t(self.lang, "m.other_bookmarks").to_string()
        } else {
            folder.to_string()
        }
    }

    /// Menu satu folder bilah bookmark.
    fn show_bookmark_folder(&self, folder: &str, x: f64, y: f64) {
        let m = Menu::new();
        self.fill_bookmark_folder(folder, &mut |it| {
            let _ = m.append(it);
        });
        self.popup(&m, x, y);
    }

    /// Menu » untuk item bilah bookmark yang tidak muat.
    fn show_bookmark_overflow(&self, items: &Value, x: f64, y: f64) {
        let m = Menu::new();
        for it in items.as_array().into_iter().flatten() {
            if let Some(f) = it["f"].as_str() {
                let sm = Submenu::new(menu_label(&self.folder_label(f)), true);
                self.fill_bookmark_folder(f, &mut |x| {
                    let _ = sm.append(x);
                });
                let _ = m.append(&sm);
            } else if let Some(i) = it["i"].as_u64().map(|i| i as usize) {
                if let Some(b) = self.store.bookmarks.get(i) {
                    let _ = m.append(&MenuItem::with_id(format!("bmo:{i}"), menu_label(&b.title), true, None));
                }
            }
        }
        self.popup(&m, (x - 280.0).max(0.0), y);
    }

    fn show_menu(&self, tab_menu: bool, x: f64, y: f64) {
        if !tab_menu {
            // Daftar bookmark di submenu ☰ → Bookmark, seperti Brave.
            let sm = &self.menus.bookmarks;
            while sm.items().len() > 5 {
                sm.remove_at(5);
            }
            self.fill_bookmark_root(&mut |it| {
                let _ = sm.append(it);
            });
        }
        #[cfg(windows)]
        {
            use tao::platform::windows::WindowExtWindows;
            use tray_icon::menu::ContextMenu;
            let pos = tray_icon::dpi::Position::Logical(tray_icon::dpi::LogicalPosition::new(if tab_menu { x } else { (x - 260.0).max(0.0) }, y));
            let m = if tab_menu { &self.menus.tab } else { &self.menus.main };
            unsafe {
                self.menu_win.set(self.win_no);
                m.show_context_menu_for_hwnd(self.window.hwnd() as isize, Some(pos));
            }
        }
        #[cfg(not(windows))]
        {
            let _ = (&self.menus, tab_menu, x, y);
            log("menu hanya tersedia di Windows");
        }
    }

    fn check_update_now(&self) {
        let p = self.proxy.clone();
        let dir = data_dir().to_path_buf();
        let lang = self.lang;
        std::thread::spawn(move || match update::check_and_stage(&dir) {
            Ok(Some(v)) => send(&p, UserEvent::UpdateReady(v)),
            Ok(None) => send(&p, UserEvent::UpdateInfo(t(lang, "d.up_to_date").into())),
            Err(e) => send(&p, UserEvent::UpdateInfo(tf(lang, "d.update_failed", &[("e", &e)]))),
        });
    }

    /// Mengembalikan true bila Ovner harus keluar.
    fn on_menu(&mut self, id: &str) -> bool {
        let tab_target = self.menu_tab.and_then(|id| self.tab_index(id));
        if let Some(i) = id.strip_prefix("bmo:").and_then(|i| i.parse::<usize>().ok()) {
            if let Some(url) = self.store.bookmarks.get(i).map(|b| b.url.clone()) {
                self.navigate_active(&url, false);
            }
            return false;
        }
        match id {
            "newtab" => {
                if self.in_tray {
                    self.show_from_tray();
                }
                self.open_tab("", true, false)
            }
            "private" => self.open_tab("", true, true),
            "reopen" => {
                let _ = self.on_key("reopen");
            }
            "show" => self.show_from_tray(),
            "hide" => self.hide_to_tray(),
            "home" => {
                let home = self.settings.borrow().home_url.trim().to_string();
                let url = if home.is_empty() { None } else { to_url(&home, &self.settings.borrow()) };
                let url = url.unwrap_or_else(|| self.newtab_url());
                self.navigate_active(&url, false);
            }
            "bookmark" => {
                if let Some(t) = self.tabs.get(self.active) {
                    if !t.url.is_empty() && !is_newtab(&t.url) {
                        // Seperti Chrome/Brave: bintang langsung menyimpan, lalu kotak kecil untuk
                        // mengganti nama dan memilih folder (atau menghapus).
                        let (u, ti) = (t.url.clone(), t.title.clone());
                        let fresh = !self.store.is_bookmarked(&u);
                        if fresh {
                            let f = self.last_bm_folder.clone();
                            self.store.add_bookmark(&ti, &u, &f);
                        }
                        self.bm_edit = Some((u, fresh));
                        self.bm_edit_from = None;
                        self.dl_bubble = false;
                        self.refresh_pages("bookmarks");
                        self.last_render_key.clear();
                        self.render();
                    }
                }
            }
            "bookmark-bar" => {
                let v = !self.settings.borrow().bookmark_bar;
                self.settings.borrow_mut().bookmark_bar = v;
                self.settings.borrow().save(data_dir());
                self.refresh_pages("settings");
                self.last_render_key.clear();
                self.render();
            }
            "bookmarks" | "history" | "settings" | "tasks" | "passwords" | "diagnostics" => self.open_internal(id),
            "shield-settings" => self.open_internal("settings"),
            "shield-allow-js" => {
                let host = self.tabs.get(self.active).and_then(|t| host_of(&t.url));
                if let Some(h) = host {
                    toggle_host(&mut self.settings.borrow_mut().script_allowed, &h);
                    self.settings.borrow().save(data_dir());
                    if let Some(wv) = self.active_webview() {
                        let _ = wv.reload();
                    }
                    self.refresh_pages("settings");
                }
            }
            "copy-urls" => {
                let text: String = self.tabs.iter().filter(|t| !is_newtab(&t.url)).map(|t| format!("{}\n", display_url(&t.url))).collect();
                win::set_clipboard(&text);
            }
            "new-identity" => {
                // Seperti Mullvad/Tor: tutup semua tab, hapus cookie, cache, dan riwayat.
                if win::confirm(t(self.lang, "d.new_identity")) {
                    self.new_identity();
                }
            }
            "shield-scripts" => self.toggle_site("scripts"),
            "shield-fp" => self.toggle_site("fp"),
            "shield-dark" => {
                if let Some(h) = self.active_site() {
                    let on = self.settings.borrow().dark_for(&h, shields::system_dark()).is_some();
                    self.set_dark_site(&h, if on { "off" } else { "on" });
                }
            }
            "shield-copy" => {
                if let Some(h) = self.active_site() {
                    let now = {
                        let mut st = self.settings.borrow_mut();
                        let now = toggle_host(&mut st.allow_copy_sites, &h);
                        st.save(data_dir());
                        now
                    };
                    if let Some(wv) = self.active_webview() {
                        if now {
                            let _ = wv.evaluate_script(shields::allow_copy_script());
                        } else {
                            let _ = wv.reload();
                        }
                    }
                    self.refresh_pages("settings");
                }
            }
            "shield-nosleep" => {
                if let Some(h) = self.active_site() {
                    let mut st = self.settings.borrow_mut();
                    toggle_host(&mut st.sleep_never_sites, &h);
                    st.save(data_dir());
                    drop(st);
                    self.refresh_pages("settings");
                }
            }
            "close-duplicates" => self.close_duplicates(),
            "sessions" => self.open_internal("sessions"),
            "shield-ads" => {
                let host = self.tabs.get(self.active).and_then(|t| host_of(&t.url));
                if let Some(h) = host {
                    self.settings.borrow_mut().toggle_exception(&h);
                    self.settings.borrow().save(data_dir());
                    // Pengecualian juga mematikan farbling: bangun ulang tab agar skripnya ikut.
                    self.script_gen += 1;
                    let a = self.active;
                    self.rebuild_tab(a);
                    self.refresh_pages("settings");
                    self.last_render_key.clear();
                    self.render();
                }
            }
            "import" => {
                let m = self.import_bookmarks(None);
                win::info(&m);
            }
            "pick" => {
                if let Some(wv) = self.active_webview() {
                    let _ = wv.evaluate_script("window.__ovnerPick && __ovnerPick()");
                    let _ = wv.focus();
                }
            }
            "split" => {
                if self.split.is_some() {
                    self.stop_split();
                } else {
                    // Pasangan: tab lain yang paling baru dibuka.
                    let a = self.active;
                    let partner = (0..self.tabs.len()).filter(|&j| j != a).max_by_key(|&j| self.tabs[j].last_active);
                    match partner {
                        Some(p) => self.start_split(p),
                        None => {
                            self.open_tab("", false, false);
                            let p = self.active + 1;
                            self.start_split(p);
                        }
                    }
                }
            }
            "tab-split" => {
                if let Some(j) = tab_target {
                    if j == self.active {
                        let _ = self.on_menu("split");
                    } else {
                        self.start_split(j);
                    }
                }
            }
            "downloads" => self.open_internal("downloads"),
            "zoom-in" => self.zoom_active(1),
            "zoom-out" => self.zoom_active(-1),
            "zoom-reset" => self.zoom_active(0),
            "print" => {
                if let Some(wv) = self.active_webview() {
                    let _ = wv.print();
                }
            }
            "findbar" => {
                let _ = self.on_key("findbar");
            }
            "devtools" => {
                if !self.settings.borrow().devtools {
                    win::info(t(self.lang, "d.devtools_off"));
                } else if let Some(wv) = self.active_webview() {
                    wv.open_devtools();
                }
            }
            "sleep-all" => {
                // Sama pengamannya dengan tidur otomatis: tab yang memutar suara, mengunduh,
                // formulirnya sedang diisi, atau situs "jangan pernah tidur" tetap hidup.
                let (mut slept, mut kept) = (0, 0);
                self.each_window(|a| {
                    for j in 0..a.tabs.len() {
                        if a.tabs[j].webview.is_none() || a.is_shown(j) {
                            continue;
                        }
                        if a.sleep_guard(j).is_some() {
                            kept += 1;
                        } else {
                            a.sleep_why = "Tidurkan semua tab lain".into();
                            a.sleep_tab(j);
                            slept += 1;
                        }
                    }
                    a.render();
                });
                log(&format!("tidurkan semua tab lain: {slept} ditidurkan, {kept} dilindungi"));
                self.trim_now();
                self.render();
            }
            "sub-extract" => {
                #[cfg(windows)]
                let owner = {
                    use tao::platform::windows::WindowExtWindows;
                    Some(self.window.hwnd() as isize)
                };
                #[cfg(not(windows))]
                let owner = None;
                let start = download_dir_of(&self.settings.borrow());
                if let Some(f) = win::pick_file(owner, t(self.lang, "m.sub_extract"), &start, ("Video", "*.mp4;*.mkv;*.webm;*.mov;*.m4v;*.avi;*.ts")) {
                    self.extract_video_subs(f, 0);
                }
            }
            "trim" => {
                // Tab di belakang diminta membuang cache dulu (tab yang sedang dilihat tidak,
                // supaya tetap lancar), lalu dirapikan cerdas 2 detik kemudian.
                self.each_window(|a| {
                    for j in 0..a.tabs.len() {
                        if let Some(wv) = &a.tabs[j].webview {
                            if !a.is_shown(j) || a.background {
                                set_memory_low(wv, true);
                            }
                        }
                    }
                });
                self.next_trim = Some(Instant::now() + Duration::from_secs(2));
                self.trim_force = true;
            }
            "filters" => {
                start_filter_update_forced(self.proxy.clone(), self.settings.borrow().clone());
                win::info(t(self.lang, "d.filters"));
            }
            "data" => win::open_folder(data_dir()),
            "clear" => {
                if win::confirm(t(self.lang, "d.clear")) {
                    if let Some(wv) = self.all_tabs().find_map(|t| t.webview.as_ref()) {
                        let _ = wv.clear_all_browsing_data();
                    }
                    self.store.clear_history();
                    self.store.flush();
                    self.refresh_pages("history");
                }
            }
            "about" => {
                let mut engine = wry::webview_version().unwrap_or_else(|_| "?".into());
                if let Some(latest) = versions::cached_latest(&data_dir()) {
                    engine = versions::status(&engine, &latest, self.lang == Lang::Id).1;
                }
                let lists = t(self.lang, if self.blocker.borrow().full { "d.lists_full" } else { "d.lists_builtin" });
                let data = data_dir().display().to_string();
                let text = tf(
                    self.lang,
                    "d.about",
                    &[("v", &update::display_version()), ("e", &engine), ("l", lists), ("c", versions::COMPONENTS), ("d", &data), ("r", update::REPO)],
                );
                // Tentang Ovner: sekaligus tawarkan periksa dan pasang update.
                if win::confirm(&format!("{text}{}", t(self.lang, "d.about_check"))) {
                    self.update_prompt = true;
                    self.check_update_now();
                }
            }
            "check-update" => {
                self.update_prompt = true;
                if let Some(v) = self.update_ready.clone() {
                    // Sudah diunduh sebelumnya: langsung tawarkan pasang.
                    send(&self.proxy, UserEvent::UpdateReady(v));
                } else {
                    self.check_update_now();
                }
            }
            "shield-record" => {
                let a = self.tabs.iter().position(|t| t.recording).unwrap_or(self.active);
                if self.tabs.get(a).is_some_and(|t| t.recording) {
                    for t in &mut self.tabs {
                        if t.recording {
                            if let Some(wv) = &t.webview {
                                win::record_disable(wv);
                            }
                        }
                        t.recording = false;
                    }
                    let report = json!({
                        "ovner": update::display_version(),
                        "engine": wry::webview_version().unwrap_or_default(),
                        "url": self.tabs[a].url,
                        "settings": {
                            "blocking": self.settings.borrow().blocking_mode, "dark": self.settings.borrow().dark_mode,
                            "farbling": self.settings.borrow().farbling, "hideWebView2": self.settings.borrow().hide_webview2,
                        },
                        "blocked": self.tabs[a].blocked.get(),
                        "events": self.problems,
                    });
                    win::set_clipboard(&serde_json::to_string_pretty(&report).unwrap_or_default());
                    let n = self.problems.len();
                    // Laporan sudah di clipboard: lepaskan isinya (bisa ribuan baris).
                    self.problems = Vec::new();
                    win::info(&tf(self.lang, "d.record_copied", &[("n", &n.to_string())]));
                } else if self.tabs.get(a).is_some_and(|t| t.webview.is_some()) {
                    self.problems.clear();
                    self.record_at = Instant::now();
                    self.tabs[a].recording = true;
                    let (p, id) = (self.proxy.clone(), self.tabs[a].id);
                    let wv = self.tabs[a].webview.as_ref().unwrap();
                    // Langganan kejadian cukup sekali per tab (memulai lagi tidak menggandakan).
                    if self.tabs[a].rec_hooked {
                        win::record_enable(wv);
                    } else {
                        win::record_problems(wv, move |name, j| send(&p, UserEvent::Problem(id, name.to_string(), j)));
                    }
                    let _ = wv.reload();
                    self.tabs[a].rec_hooked = true;
                    win::info(t(self.lang, "d.record_started"));
                }
            }
            "shield-clear-site" => {
                if let Some(h) = self.active_site() {
                    if win::confirm(&tf(self.lang, "d.clear_site", &[("h", &h)])) {
                        self.clear_site_data(&h);
                    }
                }
            }
            "tab-reload" => {
                if let Some(wv) = tab_target.and_then(|j| self.tabs[j].webview.as_ref()) {
                    let _ = wv.reload();
                }
            }
            "tab-new-window" => {
                if let Some(j) = tab_target {
                    self.detach_tab(j, None);
                }
            }
            "new-window" => {
                if self.in_tray {
                    self.show_from_tray();
                }
                self.new_window("", false);
            }
            "new-private-window" => self.new_window("", true),
            "merge-windows" => self.merge_windows(),
            "tab-duplicate" => {
                if let Some(j) = tab_target {
                    let (u, p) = (self.tabs[j].url.clone(), self.tabs[j].private);
                    self.open_tab(&u, true, p);
                }
            }
            "tab-sleep" => {
                if let Some(j) = tab_target {
                    if j == self.active {
                        // Tab aktif tidak bisa tidur: pindah dulu ke tab tetangga.
                        let other = if j + 1 < self.tabs.len() { j + 1 } else { j.saturating_sub(1) };
                        if other != j {
                            self.activate(other);
                            self.sleep_why = "diminta (menu)".into();
                            self.sleep_tab(j);
                        }
                    } else {
                        self.sleep_why = "diminta (menu)".into();
                        self.sleep_tab(j);
                    }
                    self.render();
                }
            }
            "tab-close" => {
                if let Some(j) = tab_target {
                    self.close_tab(j);
                }
            }
            "tab-close-others" => {
                if let Some(j) = tab_target {
                    self.close_other_tabs(j);
                    self.activate(0);
                }
            }
            "quit" => return true,
            _ => {}
        }
        self.menu_tab = None;
        false
    }
}

#[cfg(windows)]
fn wry_theme(t: &str) -> wry::Theme {
    match t {
        "light" => wry::Theme::Light,
        "dark" => wry::Theme::Dark,
        _ => wry::Theme::Auto,
    }
}

/// (bisa kembali, bisa maju) untuk tombol toolbar.
fn nav_state(wv: &WebView) -> (bool, bool) {
    #[cfg(windows)]
    {
        use wry::WebViewExtWindows;
        unsafe {
            let core = wv.webview();
            let mut b = windows::core::BOOL::default();
            let mut f = windows::core::BOOL::default();
            let _ = core.CanGoBack(&mut b);
            let _ = core.CanGoForward(&mut f);
            (b.as_bool(), f.as_bool())
        }
    }
    #[cfg(not(windows))]
    {
        let _ = wv;
        (true, true)
    }
}

/// Cek update terakhir gagal (mis. jaringan kantor masih meminta login): coba lagi 15 menit lagi.
static UPDATE_RETRY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Cek update Ovner dan versi WebView2 terbaru di latar (setelah `delay` detik).
fn background_update_check(p: EventLoopProxy<UserEvent>, delay: u64) {
    let dir = data_dir().to_path_buf();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(delay));
        match update::check_and_stage(&dir) {
            Ok(Some(v)) => {
                UPDATE_RETRY.store(false, std::sync::atomic::Ordering::Relaxed);
                log(&format!("update {v} siap"));
                send(&p, UserEvent::UpdateReady(v));
            }
            Ok(None) => UPDATE_RETRY.store(false, std::sync::atomic::Ordering::Relaxed),
            Err(e) => {
                UPDATE_RETRY.store(true, std::sync::atomic::Ordering::Relaxed);
                log(&format!("[update] PERINGATAN: cek update gagal (dicoba lagi 15 menit lagi): {e}"));
            }
        }
        // WebView2 terbaru dari Microsoft (paling sering sehari sekali), untuk Tentang dan Diagnostik.
        let installed = wry::webview_version().unwrap_or_default();
        match versions::refresh_latest(&dir, Some(Duration::from_secs(20 * 3600)), win::download) {
            Ok(latest) => log(&format!("WebView2: {}", versions::status(&installed, &latest, true).1)),
            Err(e) => log(&format!("[update] PERINGATAN: cek WebView2 terbaru belum bisa ({}): {e}", net_hint(&e))),
        }
    });
}

/// Siapkan daftar filter sesuai setelan lalu susun ulang mesinnya di latar bila berubah:
/// buang daftar yang tidak dipakai, unduh yang belum ada, dan (bila otomatis) perbarui yang
/// lebih tua dari seminggu.
/// Unduhan WebView2 dari server yang belum menerima satu byte pun selama ini dibantu koneksi
/// cadangan Ovner (berjalan bersamaan; yang selesai lebih dulu dipakai).
const RESCUE_AFTER: Duration = Duration::from_secs(3);
const RESCUE_AFTER_POPUP: Duration = Duration::from_millis(1200);
/// Pop-up yang diminta ditutup halaman dibiarkan hidup paling sedikit selama ini.
const POPUP_CLOSE_GRACE: Duration = Duration::from_secs(5);
/// Tab yang ditinggal baru ditangguhkan setelah tersembunyi selama ini.
const SUSPEND_DELAY: Duration = Duration::from_secs(60);
/// Pembuka pop-up dilindungi dari penangguhan/tidur selama ini setelah pop-up dibuka.
const OPENER_GUARD: Duration = Duration::from_secs(120);
/// Pop-up yang masih kosong selama ini dicatat di log.
const POPUP_BLANK_WARN: Duration = Duration::from_secs(20);

/// Jeda sebelum perubahan codec dari Pengaturan memuat ulang tab YouTube.
const CODEC_DEBOUNCE: Duration = Duration::from_secs(4);

/// Codec efektif yang terakhir dipakai tab YouTube (kosong = belum pernah diterapkan).
static CODEC_APPLIED: Mutex<Option<String>> = Mutex::new(None);

fn codec_key(blocks: &[&str], no60: bool, no_loudness: bool) -> String {
    format!("{}|{no60}|{no_loudness}", blocks.join(","))
}

fn start_filter_update(proxy: EventLoopProxy<UserEvent>, s: Settings) {
    filter_update(proxy, s, false);
}

/// Seperti `start_filter_update`, tetapi semua daftar diunduh ulang sekarang.
fn start_filter_update_forced(proxy: EventLoopProxy<UserEvent>, s: Settings) {
    filter_update(proxy, s, true);
}

fn filter_update(proxy: EventLoopProxy<UserEvent>, s: Settings, force: bool) {
    let dir = data_dir().to_path_buf();
    std::thread::spawn(move || {
        let wanted = blocker::wanted_lists(&s);
        blocker::write_custom_rules(&dir, &s.custom_rules);
        blocker::prune_lists(&dir, &wanted);
        let had_cache = blocker::cache_valid(&dir);
        let stale = if force { wanted.clone() } else { blocker::stale_lists(&dir, &wanted, s.filter_update_hours) };
        let mut changed = false;
        if force || (!stale.is_empty() && s.auto_update_filters) {
            if !force {
                std::thread::sleep(Duration::from_secs(3));
            }
            let (n, failed) = blocker::download_lists(&dir, &stale, false);
            let same = stale.len().saturating_sub(n + failed.len());
            if !failed.is_empty() && failed.len() == stale.len() {
                // Semua gagal sekaligus = jaringan belum siap (mis. halaman login FortiGate kantor
                // mencegat HTTPS), bukan daftar filter yang rusak. Dicoba lagi 15 menit kemudian.
                log(&format!("[shields] PERINGATAN: daftar filter belum bisa diperiksa ({} daftar; jaringan belum siap atau perlu login), dicoba lagi 15 menit lagi", stale.len()));
            } else {
                log(&format!("[shields] daftar filter diperiksa: {n} berubah, {same} sama, {} gagal (dari {})", failed.len(), stale.len()));
            }
            let all_failed = !failed.is_empty() && failed.len() == stale.len();
            // Semua gagal: cukup satu contoh alasan, bukan puluhan baris yang sama.
            for f in failed.iter().take(if all_failed { 1 } else { usize::MAX }) {
                log(&format!("[shields] PERINGATAN: daftar filter gagal diunduh (dicoba lagi 15 menit lagi): {f}"));
            }
            changed = n > 0;
        } else if !stale.is_empty() {
            // Pembaruan otomatis mati: hanya unduh daftar yang belum ada sama sekali.
            changed = blocker::download_lists(&dir, &stale, true).0 > 0;
        }
        if changed || !had_cache {
            let started = Instant::now();
            if let Some(bytes) = blocker::build_and_cache(&dir) {
                log(&format!("mesin filter disusun dalam {:?}", started.elapsed()));
                send(&proxy, UserEvent::EngineReady(bytes));
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Satu instance

enum Lock {
    Primary(TcpListener),
    Secondary,
    None,
}

fn acquire_lock(cmd: &str, restarted: bool) -> Lock {
    let addr = SocketAddr::from(([127, 0, 0, 1], INSTANCE_PORT));
    let attempts = if restarted { 40 } else { 2 };
    for _ in 0..attempts {
        if let Ok(l) = TcpListener::bind(addr) {
            return Lock::Primary(l);
        }
        let mut ours = false;
        if let Ok(mut s) = TcpStream::connect_timeout(&addr, Duration::from_millis(800)) {
            let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
            let mut line = String::new();
            if BufReader::new(&s).read_line(&mut line).is_ok() && line.trim() == MAGIC {
                ours = true;
                if !restarted {
                    let _ = s.write_all(format!("{cmd}\n").as_bytes());
                    return Lock::Secondary;
                }
            }
        }
        if !ours && !restarted {
            return Lock::None;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    Lock::None
}

fn stop_running_instance() {
    let addr = SocketAddr::from(([127, 0, 0, 1], INSTANCE_PORT));
    let mut asked = false;
    if let Ok(mut s) = TcpStream::connect_timeout(&addr, Duration::from_millis(800)) {
        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
        let mut line = String::new();
        if BufReader::new(&s).read_line(&mut line).is_ok() && line.trim() == MAGIC {
            let _ = s.write_all(b"exit\n");
            asked = true;
        }
    }
    if asked {
        for _ in 0..50 {
            if TcpListener::bind(addr).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        std::thread::sleep(Duration::from_millis(800));
    }
}

fn serve_lock(listener: TcpListener, proxy: EventLoopProxy<UserEvent>) {
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut s) = conn else { continue };
            let _ = s.write_all(format!("{MAGIC}\n").as_bytes());
            let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
            let mut line = String::new();
            if BufReader::new(&s).read_line(&mut line).is_err() {
                continue;
            }
            let line = line.trim();
            let cmd = match line {
                "show" => Some(Remote::Show),
                "newwin" => Some(Remote::NewWindow),
                "exit" => Some(Remote::Exit),
                _ => line
                    .strip_prefix("open ")
                    .filter(|u| u.starts_with("http://") || u.starts_with("https://") || u.starts_with("file:///"))
                    .map(|u| Remote::Open(u.to_string())),
            };
            if let Some(c) = cmd {
                send(&proxy, UserEvent::Remote(c));
            }
        }
    });
}


// ---------------------------------------------------------------------------
// Banyak jendela

impl App {
    /// Tukar keadaan jendela saat ini dengan `w`.
    fn swap_state(&mut self, w: &mut WinState) {
        use std::mem::swap;
        swap(&mut self.win_no, &mut w.no);
        swap(&mut self.window, &mut w.window);
        swap(&mut self.toolbar, &mut w.toolbar);
        swap(&mut self.sidebar, &mut w.sidebar);
        swap(&mut self.ext_panel, &mut w.ext_panel);
        swap(&mut self.toolbar_ready, &mut w.toolbar_ready);
        swap(&mut self.toolbar_h, &mut w.toolbar_h);
        swap(&mut self.toolbar_over, &mut w.toolbar_over);
        swap(&mut self.tabs, &mut w.tabs);
        swap(&mut self.active, &mut w.active);
        swap(&mut self.split, &mut w.split);
        swap(&mut self.find_open, &mut w.find_open);
        swap(&mut self.last_render_key, &mut w.last_render_key);
        swap(&mut self.last_icons_key, &mut w.last_icons_key);
        swap(&mut self.background, &mut w.background);
        swap(&mut self.bg_since, &mut w.bg_since);
        swap(&mut self.bg_suspended, &mut w.bg_suspended);
    }

    /// Jadikan jendela nomor `no` sebagai jendela saat ini. False bila tidak ada.
    fn switch_to(&mut self, no: u32) -> bool {
        if self.win_no == no {
            return true;
        }
        let Some(k) = self.others.iter().position(|w| w.no == no) else { return false };
        let mut w = self.others.remove(k);
        self.swap_state(&mut w);
        self.others.insert(k, w);
        true
    }

    fn window_count(&self) -> usize {
        1 + self.others.len()
    }

    /// Nomor semua jendela, jendela saat ini lebih dulu.
    fn window_nos(&self) -> Vec<u32> {
        std::iter::once(self.win_no).chain(self.others.iter().map(|w| w.no)).collect()
    }

    /// Jalankan `f` untuk tiap jendela (masing-masing sebagai jendela saat ini), lalu kembali.
    fn each_window(&mut self, mut f: impl FnMut(&mut App)) {
        let cur = self.win_no;
        if self.others.is_empty() {
            f(self);
            return;
        }
        for no in self.window_nos() {
            if self.switch_to(no) {
                f(self);
            }
        }
        self.switch_to(cur);
    }

    /// Jendela yang memuat tab `id`.
    fn win_of_tab(&self, id: u64) -> Option<u32> {
        if self.tabs.iter().any(|t| t.id == id) {
            return Some(self.win_no);
        }
        self.others.iter().find(|w| w.tabs.iter().any(|t| t.id == id)).map(|w| w.no)
    }

    fn win_of_window(&self, id: tao::window::WindowId) -> Option<u32> {
        if self.window.id() == id {
            return Some(self.win_no);
        }
        self.others.iter().find(|w| w.window.id() == id).map(|w| w.no)
    }

    /// Jendela tujuan sebuah kejadian (None = tidak terikat jendela).
    fn route(&self, ev: &UserEvent) -> Option<u32> {
        use UserEvent::*;
        let tab = match ev {
            Toolbar(no, _) | CloseWindow(no) => return Some(*no),
            Menu(_) => return Some(self.menu_win.get()),
            TrayClick | Remote(_) => return Some(self.focused_win),
            Content(id, _, _) | UrlChanged(id, ..) | Title(id, _) | PageLoad(id, ..) | NewTab(id, _) | Navigate(id, _) | ScriptNav(id, ..) | ProcFailed(id, ..)
            | TabMetrics(id, _) | Anubis(id, _) | Problem(id, ..) | ScriptClose(id) | NavDone(id, ..) | Upgraded(id, _) | Favicon(id, _)
            | Download(id, _) | Media(id, _) | TabFocus(id) | Ctx(id, ..) | Source(id, ..) | Shot(id, ..) | Translated(id, ..) => *id,
            DlProbe(_, tab, ..) => *tab,
            _ => return None,
        };
        self.win_of_tab(tab)
    }

    /// Semua tab beserta keadaan tampilnya (aktif/pasangan split di jendelanya).
    fn tabs_with_shown(&self) -> Vec<(&Tab, bool)> {
        let mut v: Vec<(&Tab, bool)> = self.tabs.iter().enumerate().map(|(j, t)| (t, self.is_shown(j))).collect();
        for w in &self.others {
            v.extend(w.tabs.iter().enumerate().map(|(j, t)| (t, j == w.active || w.split == Some(t.id))));
        }
        v
    }

    /// Semua tab di semua jendela.
    fn all_tabs(&self) -> impl Iterator<Item = &Tab> {
        self.tabs.iter().chain(self.others.iter().flat_map(|w| w.tabs.iter()))
    }

    /// Semua jendela sedang hemat (diminimalkan atau di tray).
    fn all_background(&self) -> bool {
        self.background && self.others.iter().all(|w| w.background)
    }

    /// Pasang WebView tab ke jendela saat ini (tab dipindah dari jendela lain).
    fn attach_webview(&self, wv: &WebView) {
        #[cfg(windows)]
        {
            use tao::platform::windows::WindowExtWindows;
            use wry::WebViewExtWindows;
            if let Err(e) = wv.reparent(self.window.hwnd() as isize) {
                log(&format!("pindah tab ke jendela lain gagal: {e}"));
            }
        }
        #[cfg(not(windows))]
        let _ = wv;
    }

    /// Minta jendela baru dengan satu tab baru (`url` kosong = halaman tab baru).
    fn new_window(&mut self, url: &str, private: bool) {
        let mut tabs = Vec::new();
        if !url.is_empty() {
            let t = self.new_tab_struct(url, "", private || self.settings.borrow().always_private);
            tabs.push(t);
        }
        self.want_windows.push(WinRequest { tabs, active: 0, private, pos: None, maximized: false, from: self.win_no, focus: true });
        log("jendela baru diminta");
    }

    /// Pindahkan tab `i` ke jendela baru (dari menu tab atau ditarik keluar dari daftar tab).
    fn detach_tab(&mut self, i: usize, pos: Option<(f64, f64)>) {
        if self.tabs.len() < 2 || i >= self.tabs.len() {
            return;
        }
        #[allow(unused_mut)]
        let mut t = self.tabs.remove(i);
        if self.split == Some(t.id) {
            self.split = None;
        }
        if let Some(wv) = &t.webview {
            let _ = wv.set_visible(false);
        }
        // Linux (pengujian): WebView tidak dipindah, tab dibangun lagi di jendela baru.
        #[cfg(not(windows))]
        {
            t.webview = None;
        }
        if i < self.active || self.active >= self.tabs.len() {
            self.active = self.active.saturating_sub(1).min(self.tabs.len() - 1);
        }
        let a = self.active;
        self.activate(a);
        log(&format!("tab dipindah ke jendela baru: {}", display_url(&t.url)));
        self.want_windows.push(WinRequest { tabs: vec![t], active: 0, private: false, pos, maximized: false, from: self.win_no, focus: true });
    }

    /// Jendela Ovner lain yang baris tabnya (atau tab vertikalnya) berada di titik layar (logis)
    /// `x`,`y`. Jendela yang paling baru difokuskan didahulukan bila bertumpuk.
    fn window_at(&self, x: f64, y: f64) -> Option<u32> {
        let mut cands: Vec<&WinState> = self.others.iter().filter(|w| !w.window.is_minimized() && w.window.is_visible()).collect();
        cands.sort_by_key(|w| self.z_order.iter().position(|&n| n == w.no).unwrap_or(usize::MAX));
        cands.into_iter().find(|w| {
            let scale = w.window.scale_factor();
            let Ok(p) = w.window.inner_position() else { return false };
            let p: tao::dpi::LogicalPosition<f64> = p.to_logical(scale);
            let size: LogicalSize<f64> = w.window.inner_size().to_logical(scale);
            let (lx, ly) = (x - p.x, y - p.y);
            if lx < 0.0 || ly < -8.0 || lx > size.width || ly > size.height {
                return false;
            }
            ly <= w.toolbar_h + 24.0 || (w.sidebar.is_some() && lx <= SIDEBAR_W + 24.0)
        })
        .map(|w| w.no)
    }

    /// Pindahkan tab `i` ke jendela `no` (diseret ke baris tabnya), di dekat titik jatuhnya.
    /// Jendela asal yang menjadi kosong ditutup.
    fn move_tab_to_window(&mut self, i: usize, no: u32, at: (f64, f64)) {
        if i >= self.tabs.len() || no == self.win_no {
            return;
        }
        let from = self.win_no;
        #[allow(unused_mut)]
        let mut t = self.tabs.remove(i);
        if self.split == Some(t.id) {
            self.split = None;
        }
        if let Some(wv) = &t.webview {
            let _ = wv.set_visible(false);
        }
        #[cfg(not(windows))]
        {
            t.webview = None;
        }
        let empty = self.tabs.is_empty();
        if !empty {
            if i < self.active || self.active >= self.tabs.len() {
                self.active = self.active.saturating_sub(1).min(self.tabs.len() - 1);
            }
            let a = self.active;
            self.activate(a);
        }
        let id = t.id;
        log(&format!("tab dipindah ke jendela {no}: {}", display_url(&t.url)));
        if !self.switch_to(no) {
            // Jendela tujuan hilang: kembalikan tab.
            self.tabs.insert(i.min(self.tabs.len()), t);
            return;
        }
        if let Some(wv) = &t.webview {
            self.attach_webview(wv);
        }
        self.tabs.push(t);
        let k = self.tabs.len() - 1;
        self.layout();
        self.activate(k);
        // Urutan di baris tab mengikuti titik jatuhnya (dihitung halaman toolbar/tab vertikal).
        let scale = self.window.scale_factor();
        if let Ok(p) = self.window.inner_position() {
            let p: tao::dpi::LogicalPosition<f64> = p.to_logical(scale);
            let (x, y) = (at.0 - p.x, at.1 - p.y);
            let js = format!("window.ovner && ovner.dropAt && ovner.dropAt({id},{x},{})", y - self.toolbar_h);
            match &self.sidebar {
                Some(sb) if x <= SIDEBAR_W + 24.0 && y > self.toolbar_h => {
                    let _ = sb.evaluate_script(&js);
                }
                _ => {
                    let _ = self.toolbar.evaluate_script(&format!("window.ovner && ovner.dropAt && ovner.dropAt({id},{x},{y})"));
                }
            }
        }
        self.focused_win = no;
        self.window.set_focus();
        if empty && self.switch_to(from) {
            // Jendela asal kosong: tutup (close_current_window memilih jendela tujuan sebagai pengganti).
            self.close_current_window();
            self.switch_to(no);
        }
        self.save_session();
    }

    /// Gabungkan semua jendela lain ke jendela saat ini.
    fn merge_windows(&mut self) {
        let mut moved: Vec<Tab> = Vec::new();
        for mut w in std::mem::take(&mut self.others) {
            #[allow(unused_mut)]
            for mut t in w.tabs.drain(..) {
                if let Some(wv) = &t.webview {
                    let _ = wv.set_visible(false);
                    #[cfg(windows)]
                    self.attach_webview(wv);
                }
                #[cfg(not(windows))]
                {
                    t.webview = None;
                }
                moved.push(t);
            }
            w.sidebar = None;
            w.window.set_visible(false);
            drop(w);
        }
        self.menu_win.set(self.win_no);
        self.z_order.clear();
        self.z_order.push(self.win_no);
        if moved.is_empty() {
            return;
        }
        log(&format!("{} tab digabung ke jendela ini", moved.len()));
        self.tabs.extend(moved);
        self.focused_win = self.win_no;
        self.layout();
        let a = self.active;
        self.activate(a);
    }

    /// Tutup jendela saat ini beserta tabnya. False bila ini jendela terakhir (perilaku lama:
    /// ke tray atau keluar).
    fn close_current_window(&mut self) -> bool {
        if self.others.is_empty() {
            return false;
        }
        let busy = self.tabs.iter().filter(|t| t.downloads_live > 0).count();
        if busy > 0 && !win::confirm(&tf(self.lang, "d.close_window_dl", &[("n", &busy.to_string())])) {
            return true;
        }
        for t in &self.tabs {
            if !is_newtab(&t.url) && !t.private && internal_page(&t.url).is_none() {
                self.closed.push(t.url.clone());
            }
        }
        let over = self.closed.len().saturating_sub(25);
        self.closed.drain(..over);
        // Jendela lain yang terakhir dipakai menjadi jendela saat ini.
        let k = self.others.iter().position(|w| w.no == self.focused_win).unwrap_or(self.others.len() - 1);
        let mut w = self.others.remove(k);
        self.swap_state(&mut w);
        w.window.set_visible(false);
        w.tabs.clear();
        w.sidebar = None;
        drop(w);
        log(&format!("jendela ditutup, sisa {}", self.window_count()));
        self.focused_win = self.win_no;
        self.last_render_key.clear();
        self.render();
        self.window.set_focus();
        self.save_session();
        true
    }

    /// Buat satu jendela baru beserta toolbarnya, lalu isi dengan tab permintaan itu.
    fn create_window(&mut self, target: &EventLoopWindowTarget<UserEvent>, req: WinRequest) -> Option<u32> {
        let back = self.win_no;
        // Ukuran seperti jendela saat ini; posisi bertingkat sedikit ke kanan bawah.
        let scale = self.window.scale_factor();
        let cur: LogicalSize<f64> = self.window.inner_size().to_logical(scale);
        let size = if cur.width >= 480.0 && cur.height >= 320.0 && !self.window.is_maximized() { (cur.width, cur.height) } else { (1100.0, 720.0) };
        let pos = req.pos.map(|(x, y)| (x - 120.0, (y - 20.0).max(0.0))).or_else(|| {
            let p: tao::dpi::LogicalPosition<f64> = self.window.outer_position().ok()?.to_logical(scale);
            let n = self.others.len() as f64 + 1.0;
            Some((p.x.max(0.0) + 32.0 * n, p.y.max(0.0) + 32.0 * n))
        });
        let theme = self.settings.borrow().theme.clone();
        let restore = |app: &mut App, tabs: Vec<Tab>| {
            if app.switch_to(req.from) || app.switch_to(back) {
                for t in tabs {
                    if let Some(wv) = &t.webview {
                        app.attach_webview(wv);
                    }
                    app.tabs.push(t);
                }
                app.render();
            }
        };
        let window = match build_window(target, &theme, !self.in_tray, req.maximized, size, pos) {
            Ok(w) => Rc::new(w),
            Err(e) => {
                log(&format!("jendela baru gagal dibuat: {e}"));
                restore(self, req.tabs);
                return None;
            }
        };
        let no = self.next_win;
        self.next_win += 1;
        let toolbar = match build_toolbar(
            &window,
            &mut self.web_context,
            &self.proxy,
            no,
            &self.browser_args,
            &theme,
            #[cfg(windows)]
            self.env.as_ref(),
        ) {
            Ok(t) => t,
            Err(e) => {
                log(&format!("toolbar jendela baru gagal dibuat: {e}"));
                restore(self, req.tabs);
                return None;
            }
        };
        self.others.push(WinState {
            tabs: Vec::new(),
            toolbar,
            sidebar: None,
            ext_panel: None,
            window,
            no,
            toolbar_ready: false,
            toolbar_h: 77.0,
            toolbar_over: 0.0,
            active: 0,
            split: None,
            find_open: false,
            last_render_key: String::new(),
            last_icons_key: String::new(),
            background: self.in_tray,
            bg_since: self.in_tray.then(Instant::now),
            bg_suspended: false,
        });
        self.switch_to(no);
        self.ensure_sidebar();
        for t in req.tabs {
            if let Some(wv) = &t.webview {
                self.attach_webview(wv);
            }
            self.tabs.push(t);
        }
        if self.tabs.is_empty() {
            let nt = self.newtab_url();
            let private = req.private || self.settings.borrow().always_private;
            let t = self.new_tab_struct(&nt, t(self.lang, "p.newtab"), private);
            self.tabs.push(t);
        }
        let a = req.active.min(self.tabs.len() - 1);
        // Linux (pengujian): naikkan toolbar di atas kotak GTK jendela (lihat StartCause::Init).
        #[cfg(not(windows))]
        {
            let _ = self.toolbar.set_visible(false);
            let _ = self.toolbar.set_visible(true);
        }
        self.layout();
        if self.in_tray {
            // Ovner di tray: tab dimuat saat jendela dibuka.
            self.active = a;
        } else {
            self.activate(a);
            if is_newtab(&self.tabs[a].url) && req.focus {
                self.focus_address();
            }
        }
        log(&format!("jendela {no} dibuka ({} tab), total {} jendela", self.tabs.len(), self.window_count()));
        Some(no)
    }

    /// Buat jendela yang diminta (dipanggil dari event loop, yang punya target jendelanya).
    fn create_pending_windows(&mut self, target: &EventLoopWindowTarget<UserEvent>) {
        let back = self.win_no;
        let mut focus_to = None;
        for req in std::mem::take(&mut self.want_windows) {
            let focus = req.focus;
            if let Some(no) = self.create_window(target, req) {
                if focus {
                    focus_to = Some(no);
                }
            }
        }
        match focus_to {
            Some(no) => {
                self.switch_to(no);
                self.focused_win = no;
                if !self.in_tray {
                    self.window.set_focus();
                }
            }
            None => {
                self.switch_to(back);
            }
        }
        self.save_session();
    }
}

// ---------------------------------------------------------------------------
// Start

struct Args {
    portable: bool,
    uninstall: bool,
    restarted: bool,
    tray: bool,
    /// Proses admin dari pemasang/update: salin exe ini ke Program Files lalu keluar.
    install_machine: bool,
    desktop: bool,
    /// Dibuka ulang dari "pasang update sekarang".
    apply_update: bool,
    /// `--new-window`: minta Ovner yang sedang jalan membuka jendela baru.
    new_window: bool,
    urls: Vec<String>,
    /// `--self-test <folder>`: uji sungguhan dengan WebView2 (lihat citest.rs).
    self_test: Option<PathBuf>,
}

fn parse_args() -> Args {
    let mut a = Args { portable: false, uninstall: false, restarted: false, tray: false, install_machine: false, desktop: false, apply_update: false, new_window: false, urls: Vec::new(), self_test: None };
    // Dibuka Windows sebagai browser default: seluruh sisa baris perintah = satu alamat/berkas,
    // tidak ada opsi lain yang dibaca (tautan berbahaya tidak bisa menyelipkan --uninstall dsb.).
    if let Some(v) = defaults::single_argument(&defaults::raw_command_line()) {
        if let Some(u) = defaults::external_target(&v) {
            a.urls.push(u);
        }
        return a;
    }
    let mut it = std::env::args().skip(1);
    while let Some(v) = it.next() {
        match v.as_str() {
            "--self-test" => a.self_test = it.next().map(PathBuf::from),
            "--portable" => a.portable = true,
            "--uninstall" => a.uninstall = true,
            "--restarted" => a.restarted = true,
            "--tray" => a.tray = true,
            "--install-machine" => a.install_machine = true,
            "--desktop" => a.desktop = true,
            "--apply-update" => a.apply_update = true,
            "--new-window" => a.new_window = true,
            s if s.starts_with("http://") || s.starts_with("https://") => a.urls.push(s.to_string()),
            s if s.starts_with("ovner://") => a.urls.push(internal_url(s.trim_start_matches("ovner://").trim_end_matches('/'))),
            // Berkas .html/.pdf atau file:/// (mis. "Buka dengan" Ovner).
            s => {
                if let Some(u) = defaults::external_target(s) {
                    a.urls.push(u);
                }
            }
        }
    }
    a
}

/// Jendela pemasang. Mengembalikan exe terpasang yang harus dijalankan (None = batal).
fn run_setup(exe: &Path) -> Option<PathBuf> {
    let lang = i18n::system_lang();
    let id = matches!(lang, i18n::Lang::Id);
    let user = install::installed_exe().exists().then(install::installed_version).flatten();
    let machine = install::machine_exe().exists().then(install::machine_installed_version).flatten();
    let html = setup_ui::page(if id { "id" } else { "en" }, &install::default_portable_dir(exe), machine.as_deref(), user.as_deref(), win::is_elevated());
    match setup_ui::run(html, |a| perform_install(exe, a, id)) {
        Ok(r) => r,
        Err(e) => {
            // WebView2 tidak bisa dipakai untuk jendela pemasang: tanya lewat kotak pesan.
            let text = if id {
                format!("Pasang Ovner {}?\n\nYa = Install di Program Files (perlu admin)\nTidak = Portable di {}\nBatal = keluar\n\n({e})", env!("CARGO_PKG_VERSION"), install::default_portable_dir(exe).display())
            } else {
                format!("Install Ovner {}?\n\nYes = Install in Program Files (needs admin)\nNo = Portable in {}\nCancel = quit\n\n({e})", env!("CARGO_PKG_VERSION"), install::default_portable_dir(exe).display())
            };
            let action = match win::ask_yes_no_cancel(&text)? {
                true => setup_ui::Action::Machine { desktop: true },
                false => setup_ui::Action::Portable { dir: install::default_portable_dir(exe), desktop: false },
            };
            match perform_install(exe, action, id) {
                Ok(t) => Some(t),
                Err(e) => {
                    win::info(&tf(lang, "d.install_failed", &[("e", &e)]));
                    None
                }
            }
        }
    }
}

/// Kerjakan pilihan pemasang. Ovner yang sedang terbuka ditutup dulu.
fn perform_install(exe: &Path, action: setup_ui::Action, id: bool) -> Result<PathBuf, String> {
    match action {
        setup_ui::Action::User => install::install_self(exe, stop_running_instance),
        setup_ui::Action::Portable { dir, desktop } => {
            stop_running_instance();
            install::install_portable(exe, &dir, desktop)
        }
        setup_ui::Action::Machine { desktop } => {
            stop_running_instance();
            if win::is_elevated() {
                install::install_machine(exe, desktop)?;
            } else {
                let args = if desktop { "--install-machine --desktop" } else { "--install-machine" };
                match win::run_elevated(exe, args) {
                    Ok(0) => {}
                    Ok(code) => return Err(if id { format!("Pemasangan di Program Files gagal (kode {code}).") } else { format!("Installing in Program Files failed (code {code}).") }),
                    Err(_) => {
                        return Err(if id {
                            "Izin admin dibatalkan atau ditolak. Tanpa akses admin, pilih Portable.".into()
                        } else {
                            "Admin permission was cancelled or denied. Without admin access, choose Portable.".into()
                        })
                    }
                }
            }
            // Instalasi per-pengguna lama tidak dipakai lagi (datanya tetap, folder data sama).
            if install::installed_exe().exists() {
                install::remove_user_install();
            }
            Ok(install::machine_exe())
        }
    }
}

/// Pasang update Program Files yang sudah diunduh (perlu admin). `asked` = pengguna baru saja
/// memilih "pasang update sekarang". True bila update terpasang (Ovner harus dibuka ulang).
fn apply_machine_update(exe: &Path, asked: bool) -> bool {
    let Some((staged, v)) = update::machine_staged(data_dir()) else { return false };
    let declined = data_dir().join("update").join("declined.txt");
    if !asked {
        // Ditolak sebelumnya untuk versi ini: tunggu pengguna memilih sendiri lewat menu.
        if std::fs::read_to_string(&declined).is_ok_and(|d| d.trim() == v) {
            return false;
        }
        let lang = i18n::resolve(&Settings::load(data_dir()).language);
        let q = if matches!(lang, i18n::Lang::Id) {
            format!("Update Ovner {v} sudah diunduh. Pasang sekarang? (Ovner terpasang di Program Files, jadi perlu izin admin.)")
        } else {
            format!("Ovner update {v} is downloaded. Install it now? (Ovner is installed in Program Files, so admin permission is needed.)")
        };
        if !win::confirm(&q) {
            let _ = std::fs::write(&declined, &v);
            return false;
        }
    }
    match win::run_elevated(&staged, "--install-machine --update") {
        Ok(0) => {
            log(&format!("update {v} terpasang di {}", exe.display()));
            let _ = std::fs::remove_dir_all(data_dir().join("update"));
            true
        }
        Ok(c) => {
            log(&format!("update {v} gagal dipasang (kode {c})"));
            false
        }
        Err(e) => {
            log(&format!("update {v} tidak dipasang: {e}"));
            false
        }
    }
}

fn run_uninstall(exe: &Path, portable: bool) {
    // Instalasi Program Files: hapus sebagai admin (Apps & features belum tentu meminta UAC).
    if install::is_machine_copy(exe) && !win::is_elevated() {
        if let Err(e) = win::run_elevated(exe, "--uninstall") {
            win::info(&format!("Ovner: {e}"));
        }
        return;
    }
    let lang = i18n::resolve(&Settings::load(&install::data_dir(exe, portable)).language);
    if !win::confirm(t(lang, "d.uninstall")) {
        return;
    }
    stop_running_instance();
    let _ = win::set_autostart(false, exe);
    install::remove_integration();
    let data = install::data_dir(exe, portable);
    if install::is_machine_copy(exe) {
        install::remove_machine_integration();
        win::delete_dirs_later(&[&data, &install::machine_dir()]);
        win::info(t(lang, "d.uninstalled"));
    } else if install::is_installed_copy(exe) {
        win::delete_dirs_later(&[&data, &install::install_dir()]);
        win::info(t(lang, "d.uninstalled"));
    } else {
        win::delete_dirs_later(&[&data]);
        win::info(t(lang, "d.uninstalled_portable"));
    }
}

fn main() {
    // Catat panic ke ovner.log sebelum proses berhenti, supaya penyebab "Ovner tiba-tiba
    // tertutup" bisa dilacak.
    std::panic::set_hook(Box::new(|info| {
        // Ditulis langsung (bukan lewat thread log) beserta jejaknya, lalu dipastikan tersimpan.
        let bt = std::backtrace::Backtrace::force_capture().to_string();
        let bt: String = bt.lines().take(60).collect::<Vec<_>>().join("\n    ");
        let thread = std::thread::current().name().unwrap_or("?").to_string();
        logging::log_now(&format!("PANIC (thread {thread}): {info}\n    {bt}"));
    }));
    let args = parse_args();
    let exe = std::env::current_exe().unwrap_or_default();
    let portable = install::is_portable(&exe, args.portable);
    update::cleanup_old();

    if args.uninstall {
        run_uninstall(&exe, portable);
        return;
    }
    // Proses admin dari pemasang / update Program Files: salin exe ini lalu keluar.
    if args.install_machine {
        let tmp = std::env::temp_dir().join("ovner-setup");
        let _ = std::fs::create_dir_all(&tmp);
        let _ = DATA_DIR.set(tmp);
        let code = match install::install_machine(&exe, args.desktop) {
            Ok(t) => {
                log(&format!("terpasang di {}", t.display()));
                0
            }
            Err(e) => {
                win::info(&tf(i18n::system_lang(), "d.install_failed", &[("e", &e)]));
                1
            }
        };
        std::process::exit(code);
    }
    // Dijalankan dari Downloads (Ovner-Setup.exe): pilih Install (Program Files) / Portable.
    if install::should_install(&exe, args.portable) {
        if let Some(target) = run_setup(&exe) {
            if std::process::Command::new(&target).args(&args.urls).spawn().is_err() {
                win::info(&format!("Ovner: {}", target.display()));
            }
        }
        return;
    }

    let data = std::env::var_os("OVNER_DATA").map(PathBuf::from).unwrap_or_else(|| install::data_dir(&exe, portable));
    let _ = std::fs::create_dir_all(&data);
    let _ = DATA_DIR.set(data);
    logging::init(data_dir());
    win::install_crash_logger(&data_dir().join("ovner.log"));
    if install::is_installed_copy(&exe) {
        install::ensure_integration(&exe, false);
    }
    // Instalasi Program Files: update yang sudah diunduh dipasang dengan izin admin.
    if install::is_machine_copy(&exe) && apply_machine_update(&exe, args.apply_update) {
        let mut c = std::process::Command::new(&exe);
        c.arg("--restarted").args(&args.urls);
        let _ = c.spawn();
        return;
    }

    let cmd = args.urls.first().map(|u| format!("open {u}")).unwrap_or_else(|| if args.new_window { "newwin".into() } else { "show".into() });
    let lock = acquire_lock(&cmd, args.restarted);
    if matches!(lock, Lock::Secondary) {
        return;
    }
    win::init_identity();

    let event_loop: EventLoop<UserEvent> = EventLoopBuilder::with_user_event().build();
    let proxy = event_loop.create_proxy();
    if let Lock::Primary(l) = lock {
        serve_lock(l, proxy.clone());
    }
    {
        let p = Mutex::new(proxy.clone());
        tray_icon::menu::MenuEvent::set_event_handler(Some(move |e: tray_icon::menu::MenuEvent| {
            if let Ok(p) = p.lock() {
                send(&p, UserEvent::Menu(e.id.0.clone()));
            }
        }));
        let p = Mutex::new(proxy.clone());
        TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
            if let TrayIconEvent::Click { button: tray_icon::MouseButton::Left, button_state: tray_icon::MouseButtonState::Up, .. } = e {
                if let Ok(p) = p.lock() {
                    send(&p, UserEvent::TrayClick);
                }
            }
        }));
    }

    #[allow(unused_mut)]
    let mut settings = Settings::load(data_dir());
    set_ui_font(&settings.ui_font);
    if args.self_test.is_some() {
        // Uji sungguhan: tanpa layar sambutan, update, autostart, atau pemulihan tab; unduhan
        // ke folder data uji.
        settings.setup_done = true;
        settings.restore_tabs = false;
        settings.check_updates = false;
        settings.autostart = false;
        settings.download_dir = data_dir().join("unduhan").display().to_string();
        let _ = std::fs::create_dir_all(&settings.download_dir);
        // Uji ekstensi Chrome: mesin WebView2 harus dibuat dengan dukungan ekstensi.
        settings.extensions_enabled = true;
    }
    // Simpan selalu: menulis versi skema setelah migrasi.
    settings.save(data_dir());
    log_start_header(&exe, portable, args.tray, &settings);
    // Sisa subtitle sementara dari sesi sebelumnya (unduhan yang dibatalkan/ditutup).
    if let Ok(rd) = std::fs::read_dir(data_dir().join("tmp")) {
        for e in rd.flatten() {
            if e.file_name().to_string_lossy().starts_with("subs-") {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    // Browser default: versi terpasang selalu didaftarkan (muncul di Aplikasi default Windows);
    // versi portabel hanya bila pengguna pernah menekan "Jadikan browser default". Alamat exe
    // diperbarui bila berubah (dipindah/diperbarui).
    if cfg!(windows) && (install::is_installed_copy(&exe) || install::is_machine_copy(&exe) || settings.default_browser_registered) {
        match defaults::register(&exe) {
            Ok(true) => log("browser default: pendaftaran Ovner diperbarui"),
            Ok(false) => {}
            Err(e) => log(&format!("browser default: gagal mendaftar ({e})")),
        }
    }
    let lang = i18n::resolve(&settings.language);
    let cached = blocker::load_cached(data_dir());
    let full = cached.is_some();
    let blocker = Rc::new(RefCell::new(Blocker::new(cached.unwrap_or_else(blocker::builtin_engine), full, data_dir())));
    start_filter_update(proxy.clone(), settings.clone());
    if settings.check_updates && cfg!(windows) {
        background_update_check(proxy.clone(), 20);
    }

    let window = match build_window(&event_loop, &settings.theme, !args.tray, !args.tray, (1280.0, 800.0), None) {
        Ok(window) => Rc::new(window),
        Err(e) => {
            logging::log_now(&format!("gagal membuat jendela Ovner: {e}"));
            std::process::exit(1);
        }
    };

    let menus = build_menus(lang);
    let tray = tray_icon::Icon::from_rgba(icon::rgba(32), 32, 32)
        .map_err(|e| log(&format!("ikon tray: {e}")))
        .ok()
        .and_then(|icon| {
            TrayIconBuilder::new()
                .with_menu(Box::new(menus.tray.clone()))
                .with_tooltip(format!("Ovner {}", update::display_version()))
                .with_icon(icon)
                .with_menu_on_left_click(false)
                .build()
                .map_err(|e| log(&format!("tray: {e}")))
                .ok()
        });
    let start_in_tray = args.tray && tray.is_some();
    if args.tray && !start_in_tray {
        window.set_visible(true);
    }

    usage::set_user_data_dir(&data_dir().join("WebView2"));
    let mut args_str = settings.browser_args();
    let ci = match args.self_test.clone().map(citest::CiRun::new) {
        Some(Ok(c)) => {
            args_str.push_str(&citest::browser_args(c.port));
            Some(c)
        }
        Some(Err(e)) => {
            eprintln!("self-test: {e}");
            std::process::exit(2);
        }
        None => None,
    };
    // Anti-blokir: proxy lokal harus jalan sebelum WebView2 dibuat (port masuk argumen).
    let antiblock_port = if settings.antiblock {
        match antiblock::start() {
            Ok(port) => {
                log(&format!("anti-blokir aktif di 127.0.0.1:{port}"));
                args_str.push_str(&antiblock::browser_args(port));
                Some(port)
            }
            Err(e) => {
                log(&format!("anti-blokir gagal dijalankan: {e}"));
                None
            }
        }
    } else {
        None
    };
    log(&format!("[sistem] argumen WebView2 yang dipakai: {}", args_str.trim()));
    #[allow(unused_mut)]
    let mut env_error: Option<String> = None;
    let mut web_context = WebContext::new(Some(data_dir().join("WebView2")));
    #[cfg(windows)]
    let env = match win::create_environment(
        &data_dir().join("WebView2"),
        &args_str,
        settings.edge_tracking_prevention,
        settings.local_crash_reports,
        settings.extensions_enabled,
    ) {
        Ok(e) => Some(e),
        Err(e) => {
            log(&format!("environment WebView2 sendiri gagal ({e}); memakai bawaan wry"));
            env_error = Some(e.to_string());
            None
        }
    };
    let toolbar = match build_toolbar(
        &window,
        &mut web_context,
        &proxy,
        0,
        &args_str,
        &settings.theme,
        #[cfg(windows)]
        env.as_ref(),
    ) {
        Ok(w) => w,
        Err(e) => {
            win::info(&tf(lang, "d.need_webview2", &[("e", &e.to_string())]));
            return;
        }
    };

    // Pemetaan proses per tab: bila Ovner pernah mati saat menunggu hasilnya (penanda
    // tertinggal), fitur ini dimatikan supaya Ovner tidak tertutup lagi.
    shields::SYSTEM_DARK.store(win::system_dark(), std::sync::atomic::Ordering::Relaxed);
    let frames_ok = frames_mapping_allowed(&data_dir(), env!("CARGO_PKG_VERSION"));
    {
        let p = proxy.clone();
        usage::start_monitor(move |stats| send(&p, UserEvent::Usage(stats)));
    }

    let ext_env = settings.extensions_enabled;
    let mut app = App {
        window,
        toolbar,
        sidebar: None,
        toolbar_ready: false,
        toolbar_h: 77.0,
        sources: Vec::new(),
        video_alt: HashMap::new(),
        source_seq: 0,
        tr_seq: 0,
        read_seq: 0,
        reading: None,
        tabs: Vec::new(),
        active: 0,
        next_id: Rc::new(Cell::new(0)),
        popups: Rc::new(RefCell::new(Vec::new())),
        closed: Vec::new(),
        settings: {
            // Codec yang dipakai halaman YouTube saat Ovner dibuka: dasar pembanding "tidak berubah".
            let (b, no60) = settings.yt_codec_blocks();
            *CODEC_APPLIED.lock().unwrap_or_else(|e| e.into_inner()) = Some(codec_key(&b, no60, settings.yt_no_loudness));
            Rc::new(RefCell::new(settings))
        },
        blocker,
        store: Store::load(data_dir()),
        vault: vault::Vault::load(data_dir()),
        pw_offer: None,
        downloads: {
            let mut v: Vec<Download> =
                store::read(&data_dir().join("downloads.json"));
            // Unduhan yang belum selesai saat Ovner ditutup tidak bisa dilanjutkan lagi.
            for d in &mut v {
                // 0.8.15: kabar "Menyiapkan komponen …" dan galatnya tertempel di nama unduhan video.
                if d.video && (d.name.starts_with("Preparing component") || d.name.starts_with("Menyiapkan komponen")) {
                    if let Some(k) = d.name.find("… (") {
                        d.error = d.name[k + "… (".len()..].trim_end_matches(')').to_string();
                    }
                    d.name = d.url.clone();
                }
                // Video yang ditunda tetap menunggu dilanjutkan.
                if d.state == "paused" && d.vspec.is_some() {
                    continue;
                }
                if d.state == "progress" || d.state == "paused" {
                    d.state = "failed".into();
                    // Sisa berkas setengah jadi (.ovnerpart/.crdownload) tidak bisa dilanjutkan:
                    // jangan biarkan memakan ruang disk (mis. 4 GB Parrot).
                    if !d.path.is_empty() && !Path::new(&d.path).exists() {
                        delete_download_files(&d.path);
                    }
                }
            }
            v
        },
        dl_bubble: false,
        dl_jobs: HashMap::new(),
        dl_skip: Rc::new(RefCell::new(HashSet::new())),
        dl_render_at: Instant::now(),
        dl_page_at: Instant::now(),
        dl_meta: HashMap::new(),
        restarting: false,
        apply_update: false,
        dl_cancelled: HashSet::new(),
        dl_forced: HashSet::new(),
        pending_confirms: Vec::new(),
        dl_rescue: HashMap::new(),
        rescue_finish: HashMap::new(),
        dl_waiting: HashMap::new(),
        dl_yield: HashSet::new(),
        dl_no_yield: HashSet::new(),
        eco_on: false,
        pdf_race: HashMap::new(),
        pdf_learned: store::read(&data_dir().join("pdf_endpoints.json")),
        bm_edit: None,
        bm_edit_from: None,
        last_bm_folder: String::new(),
        record_at: Instant::now(),
        video_jobs: HashMap::new(),
        toolbar_over: 0.0,
        web_context,
        #[cfg(windows)]
        env,
        proxy,
        browser_args: args_str,
        update_ready: None,
        update_prompt: false,
        last_sleep_check: Instant::now(),
        last_diag: Instant::now(),
        last_metrics: Instant::now(),
        yt_seen: HashMap::new(),
        last_render_key: String::new(),
        last_icons_key: String::new(),
        ui_frame: None,
        ui_pids: Vec::new(),
        ram_watch: std::collections::VecDeque::new(),
        eco_prev_idle: HashSet::new(),
        eco_logged: None,
        last_compact: Instant::now(),
        next_bg_check: None,
        last_update_check: Instant::now(),
        leak_warned: None,
        menus,
        menu_tab: None,
        _tray: tray,
        in_tray: start_in_tray,
        background: false,
        next_trim: None,
        trim_force: false,
        sleep_why: String::new(),
        started: Instant::now(),
        gpu_trim: false,
        trimmer: memtrim::Trimmer::new(),
        mem_low: false,
        mem_low_at: Instant::now(),
        bloat_at: Instant::now(),
        bloat_pending: false,
        mem_note: None,
        video_specs: HashMap::new(),
        page_subs: HashMap::new(),
        find_open: false,
        win_no: 0,
        others: Vec::new(),
        next_win: 1,
        focused_win: 0,
        menu_win: Cell::new(0),
        want_windows: Vec::new(),
        bg_since: None,
        bg_suspended: false,
        z_order: vec![0],
        eco_pids: HashSet::new(),
        eco_at: Instant::now(),
        video_req: 0,
        video_win: 0,
        lang,
        session_key: shields::session_key(),
        script_gen: 0,
        split: None,
        cname: Arc::new(Mutex::new(HashMap::new())),
        last_unresponsive: HashMap::new(),
        extensions_loaded: false,
        ext_env,
        ext_infos: Vec::new(),
        ext_loaded: HashMap::new(),
        ext_busy: None,
        ext_err: None,
        ext_restart: false,
        ext_panel: None,
        codec_dirty: false,
        codec_apply_at: None,
        sampler: usage::Sampler::new(),
        stats: Vec::new(),
        stats_at: Instant::now(),
        renderer_frames: Vec::new(),
        frames_pending: false,
        frames_at: Instant::now(),
        frames_ok,
        problems: Vec::new(),
        tab_stats: store::read(&data_dir().join("tab-stats.json")),
        sessions: store::read(&data_dir().join("sessions.json")),
        antiblock_port,
        env_error,
        diag: Vec::new(),
        diag_rows: Vec::new(),
        ci,
        diag_state: String::new(),
        quit_requested: false,
        icons_due: Some(Instant::now() + Duration::from_secs(20)),
        icons_tried: HashSet::new(),
    };
    app.refresh_ext_infos();
    app.ensure_sidebar();
    // Unduhan dari riwayat mendapat id sendiri (id unduhan baru dimulai dari 1).
    for (k, d) in app.downloads.iter_mut().enumerate() {
        d.id = (1 << 40) + k as u64;
    }

    // Pulihkan tab terakhir: hanya tab aktif yang dimuat, sisanya tidur sampai diklik.
    let restore = app.settings.borrow().restore_tabs;
    let session: Session = if restore {
        store::read(&data_dir().join("session.json"))
    } else {
        Session::default()
    };
    for st in &session.tabs {
        let t = app.new_tab_struct(&st.url, &st.title, false);
        app.tabs.push(t);
    }
    for u in &args.urls {
        let t = app.new_tab_struct(u, "", false);
        *t.allow_http.borrow_mut() = Some(u.clone());
        app.tabs.push(t);
    }
    // Pertama kali (atau setelah update dari versi tanpa setup): halaman selamat datang.
    let show_setup = !app.settings.borrow().setup_done && args.urls.is_empty();
    if show_setup {
        let t = app.new_tab_struct(&internal_url("setup"), t(lang, "p.setup"), false);
        app.tabs.push(t);
    }
    if app.tabs.is_empty() {
        let nt = app.newtab_url();
        let t = app.new_tab_struct(&nt, t(lang, "p.newtab"), false);
        app.tabs.push(t);
    }
    let first = if show_setup || !args.urls.is_empty() { app.tabs.len() - 1 } else { session.active.min(app.tabs.len() - 1) };
    // Jendela Ovner lain dari sesi terakhir: dibuat di awal event loop (tab tidur sampai diklik).
    for w in &session.windows {
        let tabs: Vec<Tab> = w.tabs.iter().map(|st| app.new_tab_struct(&st.url, &st.title, false)).collect();
        if !tabs.is_empty() {
            app.want_windows.push(WinRequest { tabs, active: w.active, private: false, pos: None, maximized: false, from: 0, focus: false });
        }
    }
    if start_in_tray {
        // Mulai di tray: tidak ada tab yang dimuat sampai jendela dibuka.
        app.active = first;
        app.background = true;
        if app.settings.borrow().efficiency_mode {
            win::set_background_mode(true);
        }
    } else {
        app.activate(first);
        if is_newtab(&app.tabs[first].url) {
            app.focus_address();
        }
    }

    // Tenggat tick tetap: dulu tiap kejadian (gerak mouse, ketikan) menunda tick 2 detik lagi,
    // sehingga indikator pemakaian dan task manager tidak pernah diperbarui saat dipakai.
    if app.ci.is_some() {
        let p = app.proxy.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_millis(300));
            send(&p, UserEvent::CiTick);
        });
    }
    let mut next_tick = Instant::now() + TICK;
    event_loop.run(move |event, target, control_flow| {
        let mut quit = false;
        let mut restart = false;
        let tick_due = Instant::now() >= next_tick;
        if tick_due {
            next_tick = Instant::now() + app.tick_every();
        }
        *control_flow = ControlFlow::WaitUntil(next_tick);
        if tick_due && !matches!(event, Event::NewEvents(StartCause::ResumeTimeReached { .. })) {
            app.on_tick();
        }
        // Arahkan kejadian ke jendelanya: jendela itu menjadi "jendela saat ini".
        match &event {
            Event::WindowEvent { window_id, .. } => match app.win_of_window(*window_id) {
                Some(no) => {
                    app.switch_to(no);
                }
                None => return,
            },
            Event::UserEvent(ev) => {
                if let Some(no) = app.route(ev) {
                    // Pesan terlambat dari jendela yang sudah ditutup: abaikan.
                    if !app.switch_to(no) && matches!(ev, UserEvent::Toolbar(..) | UserEvent::CloseWindow(_)) {
                        return;
                    }
                }
            }
            _ => {}
        }
        match event {
            // Linux (pengujian): toolbar dibuat sebelum jendela tampil sehingga tertutup kotak
            // GTK jendela; tampilkan ulang supaya naik ke atas.
            #[cfg(not(windows))]
            Event::NewEvents(StartCause::Init) => {
                let _ = app.toolbar.set_visible(false);
                let _ = app.toolbar.set_visible(true);
                app.layout();
            }
            Event::NewEvents(StartCause::ResumeTimeReached { .. }) => {
                if tick_due {
                    app.on_tick();
                }
            }
            Event::WindowEvent { event, .. } => match event {
                WindowEvent::CloseRequested => {
                    if app.close_current_window() {
                        // Jendela lain masih terbuka.
                    } else if app.settings.borrow().close_to_tray && app._tray.is_some() {
                        app.hide_to_tray();
                    } else {
                        quit = true;
                    }
                }
                WindowEvent::Resized(size) => {
                    if size.width == 0 || size.height == 0 || app.window.is_minimized() {
                        app.enter_background();
                    } else {
                        if !app.in_tray {
                            app.leave_background();
                        }
                        app.layout();
                        app.push_usage();
                    }
                }
                WindowEvent::Moved(_) => app.push_usage(),
                WindowEvent::ScaleFactorChanged { .. } => app.layout(),
                WindowEvent::ThemeChanged(_) => {
                    let dark = win::system_dark();
                    if dark != shields::system_dark() {
                        shields::SYSTEM_DARK.store(dark, std::sync::atomic::Ordering::Relaxed);
                        if app.settings.borrow().dark_mode == "system" {
                            app.apply_dark_live();
                        }
                    }
                }
                WindowEvent::Focused(true) => {
                    app.focused_win = app.win_no;
                    let no = app.win_no;
                    app.z_order.retain(|&w| w != no);
                    app.z_order.insert(0, no);
                    if !app.in_tray {
                        app.leave_background();
                    }
                    if let Some(wv) = app.active_webview() {
                        let _ = wv.focus();
                    }
                }
                _ => {}
            },
            Event::UserEvent(ev) => match ev {
                UserEvent::Toolbar(_, body) => restart = app.on_toolbar(&body),
                UserEvent::Content(id, source, body) => restart = app.on_content(id, source.as_deref(), &body),
                UserEvent::Title(id, title) => {
                    if let Some(i) = app.tab_index(id) {
                        app.tabs[i].title = title.clone();
                        if !app.tabs[i].private && app.settings.borrow().save_history {
                            let u = app.tabs[i].url.clone();
                            app.store.set_title(&u, &title);
                        }
                        app.render();
                    }
                }
                UserEvent::PageLoad(id, ev, url) => {
                    if let Some(i) = app.tab_index(id) {
                        let started = matches!(ev, PageLoadEvent::Started);
                        let t = &mut app.tabs[i];
                        t.loading = started;
                        if started {
                            t.form_dirty = false;
                            // Pindah dari situs AI ke situs lain: kembalikan "prefers-reduced-motion".
                            if t.ai_motion && !host_of(&url).is_some_and(|h| settings::host_in(&app.settings.borrow().ai_sites, &h)) {
                                t.ai_motion = false;
                                if let Some(wv) = &t.webview {
                                    win::cdp(wv, "Emulation.setEmulatedMedia", r#"{"features":[]}"#);
                                }
                            }
                        }
                        // Rekam masalah: hidupkan lagi DevTools di halaman baru (lihat win::record_enable).
                        if t.recording {
                            if let Some(wv) = &t.webview {
                                win::record_enable(wv);
                            }
                        }
                        if url.starts_with("http") && t.recent_urls.last() != Some(&url) {
                            t.recent_urls.push(url.clone());
                            if t.recent_urls.len() > 6 {
                                t.recent_urls.remove(0);
                            }
                        }
                        if !url.is_empty() {
                            t.url = url.clone();
                        }
                        if is_newtab(&t.url) {
                            t.title = i18n::t(app.lang, "p.newtab").into();
                        } else if let Some(name) = internal_page(&t.url) {
                            t.title = i18n::t(app.lang, &format!("p.{name}")).into();
                        }
                        if started && !t.private && internal_page(&t.url).is_none() && app.settings.borrow().save_history {
                            let (u, ti) = (t.url.clone(), t.title.clone());
                            app.store.visit(&u, &ti);
                        }
                        if !started {
                            app.save_session();
                        }
                        app.render();
                    }
                }
                UserEvent::NewTab(opener, url) => {
                    let private = app.tab_index(opener).is_some_and(|i| app.tabs[i].private);
                    app.open_tab(&url, true, private);
                }
                UserEvent::Navigate(id, url) => {
                    if let Some(i) = app.tab_index(id) {
                        if let Some(wv) = &app.tabs[i].webview {
                            let _ = wv.load_url(&url);
                        }
                    }
                }
                UserEvent::Download(tab, ev) => app.on_download(tab, ev),
                UserEvent::DlProbe(id, tab, req, path, res) => app.on_dl_probe(id, tab, req, path, res),
                UserEvent::DlUpdate(id, u) => app.on_dl_update(id, u),
                UserEvent::PdfRace(id, m) => app.on_pdf_race(id, m),
                UserEvent::DlRescue(id, cookie) => app.rescue_start(id, cookie),
                UserEvent::DlRescueProgress(id, got) => {
                    if let Some(d) = app.downloads.iter_mut().rev().find(|d| d.id == id && d.state == "progress") {
                        d.received = d.received.max(got as i64);
                    }
                    if app.dl_render_at.elapsed() >= Duration::from_millis(900) {
                        app.dl_render_at = Instant::now();
                        app.refresh_pages("downloads");
                        app.last_render_key.clear();
                        app.render();
                    }
                }
                UserEvent::DlRescueDone(id, r) => app.rescue_done(id, r),
                UserEvent::DlServer(id, info) => {
                    app.dl_meta.entry(id).or_default().server = info;
                    app.last_render_key.clear();
                    app.render();
                }
                UserEvent::Video(id, ev) => app.on_video(id, ev),
                UserEvent::VideoSubs(id, r) => app.on_video_subs(id, r),
                UserEvent::SubsExtracted(id, p, r) => app.on_subs_extracted(id, &p, r),
                UserEvent::PageSubs(id, r) => app.on_page_subs(id, &r),
                UserEvent::PageSubsPoll(id) => app.poll_page_subs(id),
                UserEvent::YtStats(id, r) => app.on_yt_stats(id, &r),
                UserEvent::VideoInfo(req, r) => app.on_video_info(req, r),
                UserEvent::VideoJob(id, job) => {
                    app.video_jobs.insert(id, job);
                }
                UserEvent::UrlChanged(id, url, new_doc) => {
                    if let Some(i) = app.tab_index(id) {
                        if new_doc {
                            // Halaman baru: media, bahasa, terjemahan, dan baca keras halaman lama selesai.
                            let t = &mut app.tabs[i];
                            t.media.clear();
                            t.page_lang.clear();
                            t.tr = TrState::default();
                            if app.reading == Some(id) {
                                app.reading = None;
                                let _ = app.toolbar.evaluate_script("window.ovner && ovner.readerStop && ovner.readerStop()");
                            }
                        }
                        if app.tabs[i].url != url && !url.starts_with("data:") {
                            app.tabs[i].url = url.clone();
                            // Halaman baru dicatat ke riwayat saat dimuat (PageLoad); di sini hanya
                            // perpindahan tanpa memuat ulang.
                            if !new_doc && !app.tabs[i].private && app.settings.borrow().save_history && url.starts_with("http") {
                                let ti = app.tabs[i].title.clone();
                                app.store.visit(&url, &ti);
                            }
                            app.render();
                            app.save_session();
                        }
                    }
                }
                UserEvent::Favicon(id, png) => {
                    if let Some(i) = app.tab_index(id) {
                        let url = app.tabs[i].webview.as_ref().and_then(|w| w.url().ok()).unwrap_or_default();
                        if url.starts_with("http") && internal_page(&url).is_none() {
                            app.store.set_icon(&url, &png);
                            app.render();
                        }
                    }
                }
                UserEvent::CloseWindow(_) => {
                    if app.close_current_window() {
                    } else if app.settings.borrow().close_to_tray && app._tray.is_some() {
                        app.hide_to_tray();
                    } else {
                        quit = true;
                    }
                }
                UserEvent::ScriptNav(id, url, enabled) => {
                    if let Some(i) = app.tab_index(id) {
                        let t = &app.tabs[i];
                        t.scripts_on.set(enabled);
                        if let Some(wv) = &t.webview {
                            win::set_script_enabled(wv, enabled);
                            let _ = wv.load_url(&url);
                        }
                    }
                }
                UserEvent::IconFetched(host, bytes) => {
                    if app.store.set_icon_host(&host, &bytes) {
                        app.last_render_key.clear();
                        app.render();
                    }
                }
                UserEvent::DiagItems(items, done) => app.on_diag_items(items, done),
                UserEvent::CiTick => app.ci_tick(),
                UserEvent::Media(id, hit) => app.on_media_hit(id, hit),
                UserEvent::TabFocus(_) => {
                    let _ = app.toolbar.evaluate_script("window.ovner && ovner.closePanels && ovner.closePanels()");
                }
                UserEvent::Ctx(id, cmd, info) => app.on_ctx(id, &cmd, &info),
                UserEvent::Source(id, url, step, data) => app.on_source_step(id, url, step, data),
                UserEvent::Shot(id, step, data) => app.on_shot(id, step, data),
                UserEvent::Translated(id, n, b, r) => app.on_translated(id, n, b, r),
                UserEvent::TrSel(id, v) => {
                    if let Some(wv) = app.tab_index(id).and_then(|i| app.tabs[i].webview.as_ref()) {
                        let _ = wv.evaluate_script(&format!("window.__ovnerTrB && __ovnerTrB.show({v})"));
                    }
                }
                UserEvent::TtsResult(kind, v) => post_page(&app.toolbar, kind, &v.to_string(), &format!("window.ovner && ovner.{kind}")),
                UserEvent::ExtLoaded(dir, r) => app.on_ext_loaded(dir, r),
                UserEvent::ExtInstalled(id, r) => app.on_ext_installed(id, r),
                UserEvent::ExtCrx(id, r) => app.on_ext_crx(id, r),
                UserEvent::CiEval(r) => {
                    if let Some(c) = app.ci.as_mut() {
                        c.eval = Some(r);
                    }
                }
                UserEvent::DiagRows(rows) => {
                    app.diag_rows = rows;
                    app.refresh_pages("diagnostics");
                }
                UserEvent::TabMetrics(id, json_text) => {
                    if let Some(i) = app.tab_index(id) {
                        let v: Value = serde_json::from_str(&json_text).unwrap_or_default();
                        let metric = |name: &str| {
                            v["metrics"].as_array().and_then(|a| a.iter().find(|m| m["name"] == name)).and_then(|m| m["value"].as_f64())
                        };
                        let t = &mut app.tabs[i];
                        if let Some(h) = metric("JSHeapUsedSize") {
                            t.js_heap = h as u64;
                        }
                        if let Some(task) = metric("TaskDuration") {
                            // Waktu kerja utas utama halaman (detik) → persen dari satu inti,
                            // dibagi jumlah inti agar sebanding dengan Task Manager.
                            let now = Instant::now();
                            if let Some((prev, at)) = t.perf_prev {
                                let wall = now.duration_since(at).as_secs_f64();
                                let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1) as f64;
                                if wall > 0.2 {
                                    t.tab_cpu = ((task - prev).max(0.0) / wall / cores * 100.0).clamp(0.0, 100.0);
                                }
                            }
                            t.perf_prev = Some((task, now));
                        }
                    }
                    app.refresh_pages("tasks");
                }
                UserEvent::Usage(stats) => {
                    app.stats = stats;
                    app.assign_tab_procs();
                    let cur = app.win_no;
                    app.each_window(|a| {
                        if a.win_no == cur || !a.background {
                            a.push_usage();
                        }
                    });
                    app.refresh_pages("tasks");
                }
                UserEvent::RendererFrames(frames) => {
                    app.frames_pending = false;
                    app.renderer_frames = frames;
                    app.assign_tab_procs();
                    if app.bloat_pending {
                        app.bloat_pending = false;
                        app.check_bloat();
                    }
                }
                UserEvent::PopupReady => app.adopt_popups(),
                UserEvent::CodecNow(no, r) => {
                    if app.switch_to(no) {
                        let v: Value = serde_json::from_str(&r).unwrap_or(Value::Null);
                        post_page(&app.toolbar, "codecNow", &v.to_string(), "window.ovner && ovner.codecNow");
                    }
                }
                UserEvent::DlDialog(tab) => app.on_default_dl_dialog(tab),
                UserEvent::Problem(id, name, json_text) => app.on_problem(id, &name, &json_text),
                UserEvent::DeleteCookies(tab_id, base, json_text) => {
                    let v: Value = serde_json::from_str(&json_text).unwrap_or_default();
                    if let Some(wv) = app.all_tabs().find(|t| t.id == tab_id).and_then(|t| t.webview.as_ref()) {
                        let mut n = 0;
                        for c in v["cookies"].as_array().into_iter().flatten() {
                            let domain = c["domain"].as_str().unwrap_or("").trim_start_matches('.');
                            if netfilter_base_domain(domain) == base {
                                let p = json!({"name": c["name"], "domain": c["domain"], "path": c["path"]}).to_string();
                                win::cdp(wv, "Network.deleteCookies", &p);
                                n += 1;
                            }
                        }
                        log(&format!("cookie dihapus: {base} ({n})"));
                    }
                    app.reload_site(&base);
                }
                UserEvent::ScriptClose(id) => app.script_close(id),
                UserEvent::Anubis(id, js) => {
                    if let Some(i) = app.tab_index(id) {
                        if let Some(wv) = &app.tabs[i].webview {
                            let _ = wv.evaluate_script(&js);
                        }
                    }
                }
                UserEvent::ProcFailed(id, kind, detail) => {
                    log(&format!("proses tab {id} gagal: {kind:?} ({detail})"));
                    metrics::count("proses_webview2_mati", 1);
                    if kind == win::ProcFail::Browser && !app.restarting {
                        log_crash_report();
                    }
                    match kind {
                        win::ProcFail::Browser => {
                            // Seluruh mesin berhenti: buka ulang Ovner dengan tab yang sama.
                            if args.restarted && app.started.elapsed() < Duration::from_secs(60) {
                                log("mesin kembali mati dalam satu menit; buka ulang otomatis dihentikan");
                                app.save_downloads();
                                quit = true;
                            } else {
                                restart = true;
                            }
                        }
                        win::ProcFail::Render => {
                            if let Some(i) = app.tab_index(id) {
                                if app.is_shown(i) {
                                    if let Some(wv) = &app.tabs[i].webview {
                                        let _ = wv.reload();
                                    }
                                } else {
                                    app.sleep_why = "proses halamannya mati".into();
                                    app.sleep_tab(i);
                                    app.render();
                                }
                            }
                        }
                        win::ProcFail::Unresponsive => {
                            let recent = app.last_unresponsive.get(&id).is_some_and(|t| t.elapsed() < Duration::from_secs(60));
                            if let Some(i) = app.tab_index(id).filter(|_| !recent) {
                                app.last_unresponsive.insert(id, Instant::now());
                                let title = app.tabs[i].title.clone();
                                if win::confirm(&tf(app.lang, "d.unresponsive", &[("t", &title)])) {
                                    if let Some(wv) = &app.tabs[i].webview {
                                        let _ = wv.reload();
                                    }
                                }
                            }
                        }
                        win::ProcFail::Other => {}
                    }
                }
                UserEvent::Upgraded(id, from) => {
                    if let Some(i) = app.tab_index(id) {
                        app.tabs[i].upgraded_from = Some(from);
                    }
                }
                UserEvent::NavDone(id, ok, status) => {
                    // Navigasi tab selesai tanpa menjadi unduhan: hapus tampilan menunggunya.
                    let stale: Vec<u64> = app.dl_waiting.iter().filter(|(_, w)| w.0 == id).map(|(k, _)| *k).collect();
                    for k in stale {
                        app.dl_waiting.remove(&k);
                        app.drop_waiting_entry(k);
                    }
                    if let Some(i) = app.tab_index(id) {
                        let shown_now = app.is_shown(i);
                        let t = &mut app.tabs[i];
                        if let Some(w) = t.woke_at.take() {
                            let ms = w.elapsed().as_millis();
                            if !STARTUP_LOGGED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                                log(&format!("[sistem] siap: tab pertama dimuat {ms} ms setelah dibuat, {} ms sejak Ovner mulai", app.started.elapsed().as_millis()));
                            }
                            if internal_page(&t.url).is_none() && !is_newtab(&t.url) {
                                // Kode 9/14 (koneksi diputus/dibatalkan): halaman dihentikan, mis. tab
                                // ditangguhkan atau ditinggal saat memuat (Gmail). Bukan galat.
                                let note = if ok {
                                    String::new()
                                } else if status < 0 {
                                    format!(" (server menjawab HTTP {}: halaman tidak ada/ditolak situsnya)", -status)
                                } else if status == 9 || status == 14 {
                                    format!(" (terputus/dihentikan, kode {status})")
                                } else {
                                    format!(" (gagal, kode {status})")
                                };
                                let hidden = if ms > 60_000 && !shown_now { " (waktu termasuk saat tab tersembunyi)" } else { "" };
                                log(&format!("[tab] dimuat: {} dalam {ms} ms{note}{hidden}", display_url(&t.url)));
                            }
                        }
                        // Situs tanpa HTTPS: kembali ke alamat http:// aslinya (seperti Brave).
                        // Galat koneksi/sertifikat (kode 1-12), bukan galat HTTP dari server.
                        if !ok && (1..=12).contains(&status) {
                            if let Some(orig) = t.upgraded_from.take() {
                                let strict = app.settings.borrow().https_strict;
                                log(&format!("HTTPS gagal ({status}), {} {orig}", if strict { "peringatan untuk" } else { "kembali ke" }));
                                let to = if strict {
                                    // HTTPS-only ketat: tanya dulu sebelum membuka versi http.
                                    let enc: String = url::form_urlencoded::byte_serialize(orig.as_bytes()).collect();
                                    format!("{}#{enc}", internal_url("https"))
                                } else {
                                    *t.allow_http.borrow_mut() = Some(orig.clone());
                                    orig
                                };
                                if let Some(wv) = &t.webview {
                                    let _ = wv.load_url(&to);
                                }
                            }
                        } else if ok {
                            t.upgraded_from = None;
                        }
                    }
                }
                UserEvent::EngineReady(bytes) => {
                    if let Some(engine) = blocker::engine_from_bytes(&bytes) {
                        *app.blocker.borrow_mut() = Blocker::new(engine, true, data_dir());
                        log("pemblokir memakai daftar filter lengkap");
                        app.refresh_pages("settings");
                        app.render();
                    }
                }
                UserEvent::UpdateReady(v) => {
                    app.update_ready = Some(v.clone());
                    app.render();
                    // Diminta lewat menu/Tentang: langsung tawarkan pasang dan buka ulang.
                    if std::mem::take(&mut app.update_prompt) && win::confirm(&tf(app.lang, "d.update_now", &[("v", &v)])) {
                        app.save_session();
                        app.apply_update = true;
                        restart = true;
                    }
                }
                UserEvent::UpdateInfo(msg) if app.update_prompt || !msg.is_empty() => {
                    app.update_prompt = false;
                    win::info(&msg);
                }
                UserEvent::UpdateInfo(_) => {}
                UserEvent::Menu(id) => quit = app.on_menu(&id),
                UserEvent::TrayClick => {
                    if app.in_tray {
                        app.show_from_tray();
                    } else {
                        app.hide_to_tray();
                    }
                }
                UserEvent::Remote(r) => match r {
                    // Ovner dibuka lagi (ikon/menu Start): seperti Brave, buka jendela baru;
                    // bila Ovner di tray, cukup tampilkan lagi.
                    Remote::Show if app.in_tray => app.show_from_tray(),
                    Remote::Show | Remote::NewWindow => {
                        if app.in_tray {
                            app.show_from_tray();
                        }
                        app.new_window("", false);
                    }
                    Remote::Open(u) => {
                        app.show_from_tray();
                        app.open_tab(&u, true, false);
                        let a = app.active;
                        *app.tabs[a].allow_http.borrow_mut() = Some(u);
                    }
                    Remote::Exit => quit = true,
                },
            },
            _ => {}
        }
        // Baru keluar dari mode diam (jendela dibuka lagi, unduhan mulai): kembali ke tick 1 detik.
        let every = app.tick_every();
        if next_tick > Instant::now() + every {
            next_tick = Instant::now() + every;
            *control_flow = ControlFlow::WaitUntil(next_tick);
        }
        if !app.want_windows.is_empty() && !quit && !app.quit_requested {
            app.create_pending_windows(target);
        }
        if app.quit_requested {
            quit = true;
        }
        // Mesin WebView2 mati: semua tab melapor gagal sekaligus. Buka ulang Ovner sekali saja
        // (dulu tiap tab membuka ulang sendiri sehingga muncul 5 jendela Ovner).
        if restart && !app.restarting {
            app.restarting = true;
            app.save_session();
            app.save_downloads();
            if let Ok(exe) = std::env::current_exe() {
                let mut c = std::process::Command::new(exe);
                c.arg("--restarted");
                if app.apply_update {
                    c.arg("--apply-update");
                }
                let _ = c.spawn();
            }
            quit = true;
        } else if restart {
            quit = true;
        }
        if quit {
            app.save_session();
            app.store.flush();
            if app.settings.borrow().clear_on_exit {
                if let Some(wv) = app.all_tabs().find_map(|t| t.webview.as_ref()) {
                    let _ = wv.clear_all_browsing_data();
                    std::thread::sleep(Duration::from_millis(1200));
                }
            }
            // Keluar normal: penanda pemetaan proses per tab bukan tanda crash.
            let _ = std::fs::remove_file(data_dir().join(".proses-tab"));
            // Unduhan mesin Ovner yang belum selesai dibatalkan (berkas .ovnerpart dibuang).
            for (job, _) in app.dl_jobs.values() {
                job.cancel();
            }
            // Buang semua WebView sebelum keluar supaya proses WebView2 ikut berhenti.
            app.tabs.clear();
            for w in &mut app.others {
                w.tabs.clear();
                w.sidebar = None;
            }
            app.others.clear();
            log(&format!("[sistem] Ovner keluar (berjalan {} menit)", app.started.elapsed().as_secs() / 60));
            // Keluar normal (termasuk update): penanda permintaan proses yang belum dijawab
            // bukan tanda crash, jangan sampai mematikan pemetaan proses saat mulai berikutnya.
            let _ = std::fs::remove_file(data_dir().join(".proses-tab"));
            logging::flush();
            *control_flow = ControlFlow::Exit;
        }
    });
}

#[cfg(test)]
mod download_folder_tests {
    use std::path::Path;

    #[test]
    fn categories_only_in_default_downloads() {
        let mut s = crate::settings::Settings::default();
        s.dl_box_v2 = true;
        let def = super::download_dir_of(&s);
        assert!(super::sort_downloads_here(&s, &def));
        let p = super::sorted_download_path(&s, &Path::new("D:\\Kerja\\PPI").join("PPI GAJI.pdf"));
        assert_eq!(p, Path::new("D:\\Kerja\\PPI").join("PPI GAJI.pdf"), "lokasi pilihan sendiri dipakai apa adanya");
        assert!(!super::sort_downloads_here(&s, Path::new("D:\\Kerja\\PPI")));
        // Folder unduhan diatur sendiri di Pengaturan: tidak dibuatkan subfolder.
        s.download_dir = "D:\\Unduhan".into();
        assert!(!super::sort_downloads_here(&s, Path::new("D:\\Unduhan")));
        s.download_dir.clear();
        s.dl_box_v2 = false;
        assert!(!super::sort_downloads_here(&s, &def));
    }
}

#[cfg(test)]
mod pdf_key_tests {
    #[test]
    fn keys() {
        assert_eq!(super::pdf_key("https://SIPP.bpjsketenagakerjaan.go.id/kartu/download?x=1"), "sipp.bpjsketenagakerjaan.go.id/kartu/download");
        assert_eq!(super::pdf_key("http://a.b/c.pdf#p"), "a.b/c.pdf");
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn risky_types_only() {
        for e in [".exe", "zip", ".PS1", ".bat", ".msi"] {
            assert!(risky_extension(e), "{e}");
        }
        for e in [".pdf", ".txt", ".yaml", ".xlsx", ".jpg", ""] {
            assert!(!risky_extension(e), "{e}");
        }
    }

    #[test]
    fn process_mapping_recovers_after_update() {
        let d = std::env::temp_dir().join(format!("ovner-frames-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        // Penanda lama dari 0.8.30 ("1"): versi baru mencoba lagi.
        std::fs::write(d.join(".proses-tab-mati"), "1").unwrap();
        assert!(frames_mapping_allowed(&d, "0.8.33"));
        // Satu kali tertutup: masih boleh. Dua kali di versi yang sama: dimatikan.
        std::fs::write(d.join(".proses-tab"), "1").unwrap();
        assert!(frames_mapping_allowed(&d, "0.8.33"));
        std::fs::write(d.join(".proses-tab"), "1").unwrap();
        assert!(!frames_mapping_allowed(&d, "0.8.33"));
        assert!(!frames_mapping_allowed(&d, "0.8.33"));
        // Versi berikutnya mencoba lagi.
        assert!(frames_mapping_allowed(&d, "0.8.34"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn download_sources_and_engine_hosts() {
        assert_eq!(dl_source_kind("blob:https://claude.ai/123"), "dibuat halaman (blob)");
        assert_eq!(dl_source_kind("data:application/pdf;base64,AA"), "dibuat halaman (data)");
        assert_eq!(dl_source_kind("https://files.example.com/a.pdf"), "dari server");
        assert!(engine_unsafe_host("https://web.telegram.org/a/progressive/123"));
        assert!(engine_unsafe_host("https://web.whatsapp.com/x"));
        assert!(!engine_unsafe_host("https://release-assets.githubusercontent.com/x.exe"));
        assert!(!engine_unsafe_host("https://notweb.telegram.org.evil.com/x"));
        assert!(net_hint("Security certificate ... (0x800C0019)").contains("FortiGate"));
    }

    #[test]
    fn deletes_download_leftovers_only() {
        let d = std::env::temp_dir().join(format!("ovner-del-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&d);
        let names = ["Lagu [abc].mp4", "Lagu [abc].f137.mp4.part", "Lagu [abc].f140.m4a", "Lagu [abc].mp4.ytdl", "big.iso.ovnerpart", "Lagu lain.mp4", "Lagu [abc] (1).mp4"];
        for n in names {
            std::fs::write(d.join(n), b"x").unwrap();
        }
        delete_download_files(&d.join("Lagu [abc].mp4").display().to_string());
        delete_download_files(&d.join("big.iso").display().to_string());
        std::thread::sleep(Duration::from_millis(300));
        let mut left: Vec<String> = std::fs::read_dir(&d).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
        left.sort();
        assert_eq!(left, vec!["Lagu [abc] (1).mp4", "Lagu lain.mp4"]);
        let _ = std::fs::remove_dir_all(&d);
    }
    use super::*;

    #[test]
    fn address_text_to_url() {
        let s = Settings::default();
        assert_eq!(to_url("kompas.com", &s).as_deref(), Some("https://kompas.com"));
        assert_eq!(to_url("detik.com/berita?id=1", &s).as_deref(), Some("https://detik.com/berita?id=1"));
        assert_eq!(to_url("https://a.id/x", &s).as_deref(), Some("https://a.id/x"));
        assert_eq!(to_url("localhost:8080", &s).as_deref(), Some("http://localhost:8080"));
        assert_eq!(to_url("192.168.1.1", &s).as_deref(), Some("http://192.168.1.1"));
        assert_eq!(to_url("harga emas hari ini", &s).as_deref(), Some("https://www.google.com/search?q=harga+emas+hari+ini"));
        assert_eq!(to_url("rust", &s).as_deref(), Some("https://www.google.com/search?q=rust"));
        assert_eq!(to_url("8.8.8.8", &s).as_deref(), Some("https://8.8.8.8"));
        assert_eq!(to_url("ovner://settings", &s).as_deref(), Some(internal_url("settings").as_ref()));
        // !bangs dan No Search
        assert_eq!(to_url("rust !w", &s).as_deref(), Some("https://en.wikipedia.org/w/index.php?search=rust"));
        let mut ns = Settings::default();
        ns.no_search = true;
        assert_eq!(to_url("harga emas", &ns), None);
        assert_eq!(to_url("kompas.com", &ns).as_deref(), Some("https://kompas.com"));
    }

    #[test]
    fn message_origin() {
        assert!(same_origin("https://bank.example/login?x=1", "https://bank.example/home"));
        assert!(same_origin("https://bank.example:443/", "https://bank.example/"));
        assert!(same_origin(&internal_url("settings"), &format!("{}#bagian", internal_url("settings"))));
        assert!(!same_origin("https://iklan.example/", "https://bank.example/"), "iframe situs lain");
        assert!(!same_origin("http://bank.example/", "https://bank.example/"), "skema lain");
        assert!(!same_origin("https://bank.example:8443/", "https://bank.example/"), "port lain");
        assert!(!same_origin("https://evil.example/", &internal_url("settings")), "situs ke halaman internal");
        assert!(!same_origin(&internal_url("newtab"), &internal_url("settings")), "halaman internal lain");
        assert!(!same_origin("blob:https://bank.example/1", "https://bank.example/"));
        assert!(!same_origin("", "https://bank.example/"));
        assert!(!same_origin("https://bank.example/", ""));
    }

    #[test]
    fn internal_pages_and_display() {
        assert_eq!(internal_page(&internal_url("settings")), Some("settings"));
        assert_eq!(internal_page("https://ovner.example/"), None);
        assert_eq!(display_url(&internal_url("newtab")), "");
        assert_eq!(display_url(&internal_url("history")), "ovner://history");
        assert_eq!(display_url("about:blank"), "");
        assert_eq!(display_url("https://a.id/"), "https://a.id/");
    }

    #[test]
    fn https_upgrade_skips_local_and_internal() {
        assert_eq!(upgrade_https("http://kompas.com/x").as_deref(), Some("https://kompas.com/x"));
        assert_eq!(upgrade_https("http://localhost:8080/"), None);
        assert_eq!(upgrade_https("http://192.168.1.5/"), None);
        assert_eq!(upgrade_https("https://a.id/"), None);
        assert_eq!(upgrade_https(&internal_url("settings")), None);
    }
}
