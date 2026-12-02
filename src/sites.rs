//! Perlakuan khusus situs: situs AI (blokir telemetri, anatomi RAM) dan YouTube (SponsorBlock,
//! Return YouTube Dislike, DeArrow, pemutar ringan mpv). Bagian halamannya ada di
//! `ui/sites.js`; di sini aturan, pengambilan API (dengan cache), dan pengurai yang bisa dites.
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

// ───────────────────────── situs AI: telemetri ─────────────────────────

/// Host pihak ketiga yang hanya dipakai untuk pemantauan/telemetri (cocok juga subdomainnya).
/// Sengaja tidak memuat host fitur (mis. feature gate Statsig): memblokirnya bisa membuat fitur
/// situs hilang.
const AI_TELEMETRY_HOSTS: &[&str] = &[
    "sentry.io",
    "sentry-cdn.com",
    "segment.io",
    "segment.com",
    "segmentapis.com",
    "amplitude.com",
    "mixpanel.com",
    "mxpnl.com",
    "hotjar.com",
    "hotjar.io",
    "fullstory.com",
    "clarity.ms",
    "google-analytics.com",
    "googletagmanager.com",
    "doubleclick.net",
    "intercom.io",
    "intercomcdn.com",
    "intercomassets.com",
    "events.data.microsoft.com",
    "events.statsigapi.net",
];

/// Permintaan dari halaman situs AI ini hanya telemetri? (`host` huruf kecil, `path` termasuk
/// query.)
pub fn ai_telemetry_block(host: &str, path: &str) -> bool {
    let h = host.trim_end_matches('.');
    if AI_TELEMETRY_HOSTS.iter().any(|t| h == *t || h.ends_with(&format!(".{t}"))) {
        return true;
    }
    // Datadog RUM: browser-intake-datadoghq.com, browser-intake-us5-datadoghq.com, ...
    if h.contains("browser-intake") && h.contains("datadoghq") {
        return true;
    }
    // Statsig: hanya pencatatan peristiwa, bukan pengambilan feature gate (/v1/initialize).
    // "/v1/rgstr" khas Statsig, juga lewat proxy situs (ab.chatgpt.com, statsig.anthropic.com).
    if path.starts_with("/v1/rgstr") || (h.contains("statsig") && path.contains("log_event")) {
        return true;
    }
    // Telemetri Gemini/Google.
    h == "play.google.com" && path.starts_with("/log")
}

// ───────────────────────── situs AI: anatomi RAM ─────────────────────────

/// Satu baris log dari hasil CDP `Performance.getMetrics`.
pub fn anatomy_line(site: &str, proc_mb: u64, metrics_json: &str) -> Option<String> {
    let v: Value = serde_json::from_str(metrics_json).ok()?;
    let m: HashMap<&str, f64> = v["metrics"].as_array()?.iter().filter_map(|x| Some((x["name"].as_str()?, x["value"].as_f64()?))).collect();
    let mb = |k: &str| m.get(k).copied().unwrap_or(0.0) / 1_048_576.0;
    let n = |k: &str| m.get(k).copied().unwrap_or(0.0) as u64;
    if !m.contains_key("JSHeapUsedSize") {
        return None;
    }
    Some(format!(
        "[ram] anatomi tab {site}: proses {proc_mb} MB · heap JS {:.0}/{:.0} MB · elemen {} · dokumen {} · frame {} · listener {}",
        mb("JSHeapUsedSize"),
        mb("JSHeapTotalSize"),
        n("Nodes"),
        n("Documents"),
        n("Frames"),
        n("JSEventListeners")
    ))
}

// ───────────────────────── YouTube ─────────────────────────

/// ID video YouTube yang sah (11 karakter).
pub fn valid_video_id(id: &str) -> bool {
    id.len() == 11 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// 4 karakter pertama SHA-256 ID video: SponsorBlock/DeArrow dicari lewat awalan hash ini,
/// jadi server tidak tahu video mana yang ditonton.
pub fn hash_prefix(id: &str) -> String {
    use sha2::{Digest, Sha256};
    let d = Sha256::digest(id.as_bytes());
    format!("{:02x}{:02x}", d[0], d[1])
}

/// Segmen yang dilewati untuk video `id` dari jawaban `/api/skipSegments/<awalan>`.
pub fn sb_segments(json_text: &str, id: &str) -> Vec<Value> {
    let v: Value = serde_json::from_str(json_text).unwrap_or(Value::Null);
    let Some(list) = v.as_array() else { return Vec::new() };
    let Some(video) = list.iter().find(|x| x["videoID"].as_str() == Some(id)) else { return Vec::new() };
    video["segments"]
        .as_array()
        .map(|segs| {
            segs.iter()
                .filter(|s| s["actionType"].as_str().unwrap_or("skip") == "skip")
                .filter_map(|s| {
                    let a = s["segment"][0].as_f64()?;
                    let b = s["segment"][1].as_f64()?;
                    (b > a && b - a >= 1.0).then(|| json!({"segment": [a, b], "category": s["category"], "UUID": s["UUID"]}))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Jumlah dislike dari jawaban Return YouTube Dislike.
pub fn ryd_dislikes(json_text: &str) -> Option<i64> {
    let v: Value = serde_json::from_str(json_text).ok()?;
    v["dislikes"].as_i64()
}

/// Judul DeArrow terbaik untuk video `id` dari jawaban `/api/branding/<awalan>`: judul bukan
/// asli dengan suara tidak negatif (atau dikunci). Tanda `>` di depan (jangan diformat) dibuang.
pub fn dearrow_title(json_text: &str, id: &str) -> Option<String> {
    let v: Value = serde_json::from_str(json_text).ok()?;
    let titles = v[id]["titles"].as_array()?;
    let t = titles.iter().find(|t| t["original"].as_bool() != Some(true) && (t["locked"].as_bool() == Some(true) || t["votes"].as_i64().unwrap_or(0) >= 0))?;
    let s = t["title"].as_str()?.trim().trim_start_matches('>').trim();
    (!s.is_empty()).then(|| s.chars().take(300).collect())
}

/// Cache jawaban API (per alamat) supaya pindah-pindah video tidak meminta ulang.
static CACHE: Mutex<Option<HashMap<String, (Instant, Option<String>)>>> = Mutex::new(None);
const CACHE_TTL: Duration = Duration::from_secs(1800);

/// GET dengan cache. `Ok(None)` = server menjawab 404 (tidak ada data untuk video ini).
fn cached_get(url: &str) -> Result<Option<String>, String> {
    if let Some((t, v)) = CACHE.lock().ok().and_then(|c| c.as_ref().and_then(|m| m.get(url).cloned())) {
        if t.elapsed() < CACHE_TTL {
            return Ok(v);
        }
    }
    let ua = format!("Ovner/{}", env!("CARGO_PKG_VERSION"));
    let r = crate::net::get(url, &[("User-Agent", ua.as_str()), ("Accept", "application/json")])?;
    let v = match r.status {
        200 => Some(r.text()),
        404 => None,
        s => return Err(format!("HTTP {s}")),
    };
    if let Ok(mut c) = CACHE.lock() {
        let m = c.get_or_insert_with(HashMap::new);
        if m.len() > 2000 {
            m.clear();
        }
        m.insert(url.to_string(), (Instant::now(), v.clone()));
    }
    Ok(v)
}

/// Segmen SponsorBlock untuk `id` (kategori `cats`).
pub fn fetch_sponsorblock(id: &str, cats: &[String]) -> Result<Vec<Value>, String> {
    let cats = serde_json::to_string(cats).unwrap_or_else(|_| "[\"sponsor\"]".into());
    let url = format!("https://sponsor.ajay.app/api/skipSegments/{}?categories={}&actionTypes={}", hash_prefix(id), crate::net::enc(&cats), crate::net::enc("[\"skip\"]"));
    Ok(cached_get(&url)?.map(|t| sb_segments(&t, id)).unwrap_or_default())
}

/// Jumlah dislike untuk `id`.
pub fn fetch_ryd(id: &str) -> Result<Option<i64>, String> {
    let url = format!("https://returnyoutubedislikeapi.com/votes?videoId={id}");
    Ok(cached_get(&url)?.and_then(|t| ryd_dislikes(&t)))
}

/// Judul DeArrow untuk beberapa video (satu permintaan per awalan hash, berurutan).
pub fn fetch_dearrow(ids: &[String]) -> Map<String, Value> {
    let mut out = Map::new();
    for id in ids.iter().filter(|i| valid_video_id(i)).take(40) {
        let url = format!("https://sponsor.ajay.app/api/branding/{}", hash_prefix(id));
        if let Ok(Some(t)) = cached_get(&url) {
            if let Some(title) = dearrow_title(&t, id) {
                out.insert(id.clone(), Value::String(title));
            }
        }
    }
    out
}

/// Catat galat API paling banyak sekali per 10 menit per jenis (tanpa internet setiap video
/// akan gagal; log tidak perlu penuh).
pub fn note_error(what: &'static str, e: &str) {
    static LAST: Mutex<Option<HashMap<&'static str, Instant>>> = Mutex::new(None);
    let due = LAST.lock().map(|mut m| {
        let m = m.get_or_insert_with(HashMap::new);
        let due = m.get(what).is_none_or(|t| t.elapsed() > Duration::from_secs(600));
        if due {
            m.insert(what, Instant::now());
        }
        due
    });
    if due.unwrap_or(true) {
        crate::log(&format!("[youtube] {what} gagal: {e}"));
    }
}

// ───────────────────────── pemutar ringan (mpv) ─────────────────────────

/// Pemutar ringan sedang disiapkan (klik ganda tidak membuka dua mpv).
pub static MPV_STARTING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Format yt-dlp untuk mpv sesuai dekoder GPU komputer ini (`codec_hw` = "h264=1;vp9=0;av1=0").
/// Tanpa dekoder GPU: H.264 ≤ 720p ≤ 30fps, yang paling ringan didekode CPU.
pub fn mpv_format(codec_hw: &str) -> String {
    let has = |k: &str| codec_hw.split(';').any(|p| p == format!("{k}=1"));
    if has("vp9") {
        "bv*[height<=?1080][vcodec^=vp09]+ba/bv*[height<=?1080]+ba/b".into()
    } else if has("h264") {
        "bv*[height<=?1080][vcodec^=avc1]+ba/bv*[height<=?1080]+ba/b".into()
    } else {
        "bv*[height<=?720][fps<=?30][vcodec^=avc1]+ba/bv*[height<=?720]+ba/b".into()
    }
}

/// Argumen mpv untuk melanjutkan video YouTube `id` dari detik `at`.
pub fn mpv_args(id: &str, at: u64, ytdlp: &str, deno: Option<&str>, codec_hw: &str) -> Vec<String> {
    let mut a = vec![
        format!("https://www.youtube.com/watch?v={id}"),
        format!("--ytdl-format={}", mpv_format(codec_hw)),
        // "-append" = satu pasangan kunci=nilai utuh (tidak dipecah di koma), aman untuk jalur
        // folder yang berisi koma.
        format!("--script-opts-append=ytdl_hook-ytdl_path={ytdlp}"),
        "--hwdec=auto-safe".into(),
        "--force-window=immediate".into(),
        "--keep-open=no".into(),
        "--autofit-larger=90%x90%".into(),
        // Penyangga lebih kecil dari bawaan mpv (150 MiB): RAM tetap kecil.
        "--demuxer-max-bytes=64MiB".into(),
        "--demuxer-max-back-bytes=16MiB".into(),
        "--title=${media-title} — Ovner (mpv)".into(),
    ];
    if let Some(d) = deno {
        a.push(format!("--ytdl-raw-options-append=js-runtimes=deno:{d}"));
    }
    if at > 0 {
        a.push(format!("--start={at}"));
    }
    a
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ai_telemetry_rules() {
        assert!(ai_telemetry_block("o123.ingest.us.sentry.io", "/api/1/envelope/"));
        assert!(ai_telemetry_block("browser-intake-us5-datadoghq.com", "/api/v2/rum"));
        assert!(ai_telemetry_block("statsig.anthropic.com", "/v1/rgstr?k=1"));
        assert!(!ai_telemetry_block("statsig.anthropic.com", "/v1/initialize"));
        assert!(ai_telemetry_block("ab.chatgpt.com", "/v1/rgstr?k=client-x"));
        assert!(!ai_telemetry_block("ab.chatgpt.com", "/v1/initialize"));
        assert!(ai_telemetry_block("play.google.com", "/log?format=json"));
        assert!(!ai_telemetry_block("play.google.com", "/store/apps"));
        assert!(!ai_telemetry_block("claude.ai", "/api/organizations"));
        assert!(!ai_telemetry_block("notsentry.io.example.com", "/"));
        assert!(!ai_telemetry_block("chatgpt.com", "/backend-api/conversation"));
    }

    #[test]
    fn anatomy_from_metrics() {
        let j = r#"{"metrics":[{"name":"JSHeapUsedSize","value":125829120},{"name":"JSHeapTotalSize","value":167772160},{"name":"Nodes","value":25300},{"name":"Documents","value":3},{"name":"Frames","value":2},{"name":"JSEventListeners","value":4100}]}"#;
        let l = anatomy_line("claude.ai", 341, j).unwrap();
        assert!(l.contains("heap JS 120/160 MB") && l.contains("elemen 25300") && l.contains("proses 341 MB"), "{l}");
        assert!(anatomy_line("x", 1, "{}").is_none());
    }

    #[test]
    fn youtube_parsers() {
        assert!(valid_video_id("dQw4w9WgXcQ"));
        assert!(!valid_video_id("dQw4w9WgXc"));
        assert!(!valid_video_id("dQw4w9WgXc/"));
        assert_eq!(hash_prefix("dQw4w9WgXcQ").len(), 4);
        let sb = r#"[{"videoID":"aaaaaaaaaaa","segments":[{"segment":[1,2],"category":"sponsor","UUID":"x","actionType":"skip"}]},
                    {"videoID":"dQw4w9WgXcQ","segments":[{"segment":[10.5,40],"category":"sponsor","UUID":"u1","actionType":"skip"},
                                                       {"segment":[50,50.3],"category":"intro","UUID":"u2","actionType":"skip"},
                                                       {"segment":[60,70],"category":"sponsor","UUID":"u3","actionType":"mute"}]}]"#;
        let segs = sb_segments(sb, "dQw4w9WgXcQ");
        assert_eq!(segs.len(), 1);
        assert_eq!(segs[0]["UUID"], "u1");
        assert!(sb_segments("not json", "dQw4w9WgXcQ").is_empty());
        assert_eq!(ryd_dislikes(r#"{"id":"x","likes":10,"dislikes":42}"#), Some(42));
        let da = r#"{"dQw4w9WgXcQ":{"titles":[{"title":"Original","original":true,"votes":5},{"title":">Judul jujur","original":false,"votes":0,"locked":false}]}}"#;
        assert_eq!(dearrow_title(da, "dQw4w9WgXcQ").as_deref(), Some("Judul jujur"));
        let neg = r#"{"dQw4w9WgXcQ":{"titles":[{"title":"x","original":false,"votes":-1,"locked":false}]}}"#;
        assert_eq!(dearrow_title(neg, "dQw4w9WgXcQ"), None);
    }

    #[test]
    fn mpv_arguments() {
        let a = mpv_args("dQw4w9WgXcQ", 75, "C:\\o\\yt-dlp.exe", Some("C:\\o\\deno.exe"), "h264=0;vp9=0;av1=0");
        assert_eq!(a[0], "https://www.youtube.com/watch?v=dQw4w9WgXcQ");
        assert!(a.iter().any(|x| x == "--start=75"));
        assert!(a.iter().any(|x| x.contains("height<=?720") && x.contains("avc1")));
        assert!(a.iter().any(|x| x == "--ytdl-raw-options-append=js-runtimes=deno:C:\\o\\deno.exe"));
        let b = mpv_args("dQw4w9WgXcQ", 0, "y", None, "h264=1;vp9=1;av1=1");
        assert!(!b.iter().any(|x| x.starts_with("--start")));
        assert!(b.iter().any(|x| x.contains("vp09")));
    }
}
