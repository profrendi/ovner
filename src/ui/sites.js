// Perlakuan khusus situs (bingkai utama saja), semuanya bisa dimatikan di Pengaturan →
// "Situs AI dan YouTube":
// - situs AI (ChatGPT, Claude, Gemini, ...): lapor ke Ovner (reduced motion, anatomi RAM) dan
//   pesan lama tidak digambar ulang selama di luar layar (CSS content-visibility);
// - YouTube: SponsorBlock, Return YouTube Dislike, judul DeArrow, audio asli, dan tombol
//   "Putar di pemutar ringan" (mpv + yt-dlp).
// Data API diambil Ovner (Rust), bukan halaman: halaman tidak bisa memakai saluran ini untuk
// meminta alamat lain. Semua elemen dibuat tanpa innerHTML (YouTube memakai Trusted Types).
(function () {
  if (window.top !== window || window.__ovnerSites) return;
  const all = window.__ovnerCfg || {};
  const cfg = all.sites;
  if (!cfg || !/^https:$/.test(location.protocol)) return;
  try { Object.defineProperty(window, "__ovnerSites", { value: true }); } catch (e) { return; }
  // Saluran diambil sekarang: privacy.js sesudah ini menyembunyikan chrome.webview.
  const cw = window.chrome && window.chrome.webview;
  const send = cw && cw.postMessage ? cw.postMessage.bind(cw) : null;
  const ipc = window.ipc;
  const post = (o) => { try { const s = JSON.stringify(o); if (send) send(s); else if (ipc) ipc.postMessage(s); } catch (e) {} };
  const host = location.hostname.replace(/^www\./, "").toLowerCase();
  const onList = (list) => (list || []).some((h) => host === h || host.endsWith("." + h));
  const ID = all.lang !== "en";
  const whenBody = (f) => { if (document.body) f(); else addEventListener("DOMContentLoaded", f, { once: true }); };
  // Pengamat DOM hemat: perubahan hanya menjadwalkan `f` paling cepat tiap `ms`.
  function watch(ms, f) {
    let t = 0;
    const run = () => { t = 0; try { f(); } catch (e) {} };
    const mo = new MutationObserver(() => { if (!t) t = setTimeout(run, ms); });
    whenBody(() => { mo.observe(document.body, { childList: true, subtree: true }); run(); });
  }

  if (onList(cfg.ai)) ai();
  else if (cfg.yt && host === "youtube.com") youtube(cfg.yt);

  // ───────────────────────── situs AI ─────────────────────────
  function ai() {
    post({ t: "ai-page" });
    if (!cfg.aiLazy) return;
    // Satu elemen per pesan. Bila situs mengganti strukturnya, pemilih ini tidak cocok lagi dan
    // fitur ini diam saja (halaman tetap normal).
    const SEL = /(^|\.)claude\.ai$/.test(host) ? "[data-test-render-count]"
      : /(^|\.)gemini\.google\.com$/.test(host) ? "user-query, model-response"
      : /(^|\.)(chatgpt\.com|chat\.openai\.com)$/.test(host) ? 'article[data-testid^="conversation-turn"]'
      : "";
    if (!SEL) return;
    const KEEP = 4; // pesan terakhir tidak disentuh (sedang dibaca/ditulis)
    const st = document.createElement("style");
    // "auto 600px": sebelum pernah digambar dianggap 600px; sesudahnya ukuran aslinya diingat
    // sehingga posisi gulir tidak melompat. Cari (Ctrl+F) tetap menemukan teksnya.
    st.textContent = "[data-ovner-lazy]{content-visibility:auto;contain-intrinsic-size:auto 600px}";
    watch(1500, () => {
      if (!st.isConnected) (document.head || document.documentElement).append(st);
      const msgs = document.querySelectorAll(SEL);
      const cut = msgs.length - KEEP;
      for (let i = 0; i < msgs.length; i++) {
        const e = msgs[i];
        const lazy = e.hasAttribute("data-ovner-lazy");
        if (i < cut && !lazy) e.setAttribute("data-ovner-lazy", "");
        else if (i >= cut && lazy) e.removeAttribute("data-ovner-lazy");
      }
    });
  }

  // ───────────────────────── YouTube ─────────────────────────
  function youtube(Y) {
    const W = ID
      ? { skipped: "Dilewati: ", undo: "Batal", mpv: "Putar di pemutar ringan (mpv)", mpvStart: "Membuka pemutar ringan…", orig: "Audio asli dipilih",
          cat: { sponsor: "sponsor", selfpromo: "promosi diri", interaction: "ajakan subscribe/like", intro: "pembuka", outro: "penutup", preview: "cuplikan", music_offtopic: "bagian non-musik", filler: "selingan" } }
      : { skipped: "Skipped: ", undo: "Undo", mpv: "Play in light player (mpv)", mpvStart: "Opening the light player…", orig: "Original audio selected",
          cat: { sponsor: "sponsor", selfpromo: "self-promotion", interaction: "subscribe/like reminder", intro: "intro", outro: "outro", preview: "preview", music_offtopic: "non-music part", filler: "filler" } };
    const VID = /^[A-Za-z0-9_-]{11}$/;
    // Permintaan ke Ovner dan jawabannya (Ovner memanggil __ovnerYtReply(q, data); q 0 = kabar).
    let q = 0;
    const waits = new Map();
    function api(req, cb) {
      const n = ++q;
      waits.set(n, cb);
      if (waits.size > 60) waits.delete(waits.keys().next().value);
      post(Object.assign({ t: "yt-api", q: n }, req));
    }
    try {
      Object.defineProperty(window, "__ovnerYtReply", {
        value: (n, data) => {
          if (n === 0) { if (data && typeof data.toast === "string") toast(data.toast); return; }
          const f = waits.get(n);
          if (!f) return;
          waits.delete(n);
          try { f(data); } catch (e) {}
        },
      });
    } catch (e) { return; }

    const player = () => document.getElementById("movie_player");
    const mainVideo = () => { const p = player(); return p && p.querySelector("video"); };

    // Kabar kecil di pojok kiri bawah video (ikut tampil saat layar penuh).
    let toastEl = null, toastT = 0;
    function toast(text, action, onAction) {
      const p = player();
      if (!p) return;
      if (!toastEl) {
        toastEl = document.createElement("ovner-yt-toast");
        toastEl.style.cssText = "all:initial;position:absolute;left:12px;bottom:64px;z-index:70;display:flex;gap:10px;align-items:center;padding:7px 12px;border-radius:8px;background:rgba(20,20,20,.88);color:#fff;font:13px/1.3 'Segoe UI',Roboto,Arial,sans-serif;max-width:70%;pointer-events:auto";
      }
      if (toastEl.parentNode !== p) p.append(toastEl);
      toastEl.replaceChildren();
      const t = document.createElement("span");
      t.textContent = text;
      toastEl.append(t);
      if (action && onAction) {
        const b = document.createElement("ovner-yt-btn");
        b.style.cssText = "all:initial;cursor:pointer;color:#3ea6ff;font:600 13px/1.3 'Segoe UI',Roboto,Arial,sans-serif";
        b.textContent = action;
        b.addEventListener("click", (e) => { e.stopPropagation(); hideToast(); try { onAction(); } catch (er) {} });
        toastEl.append(b);
      }
      toastEl.style.display = "flex";
      clearTimeout(toastT);
      toastT = setTimeout(hideToast, 6000);
    }
    function hideToast() { if (toastEl) toastEl.style.display = "none"; }

    // ── video yang sedang dibuka ──
    let vid = "", segs = [], skipped = new Set(), audioFor = "";
    function onNav() {
      const v = location.pathname === "/watch" ? new URLSearchParams(location.search).get("v") || "" : "";
      if (v === vid) return;
      vid = VID.test(v) ? v : "";
      segs = [];
      skipped = new Set();
      for (const e of document.querySelectorAll("ovner-ryd")) e.remove();
      if (!vid) return;
      const cur = vid;
      if (Y.sb) api({ k: "sb", v: cur }, (d) => {
        if (cur !== vid || !Array.isArray(d)) return;
        segs = d.filter((s) => s && Array.isArray(s.segment) && typeof s.segment[0] === "number" && typeof s.segment[1] === "number" && s.segment[1] > s.segment[0]);
      });
      if (Y.ryd) api({ k: "ryd", v: cur }, (n) => { if (cur === vid && typeof n === "number" && n >= 0) dislikes(cur, n, 0); });
      if (Y.orig) setTimeout(() => originalAudio(cur, 0), 1200);
    }
    document.addEventListener("yt-navigate-finish", onNav);
    whenBody(onNav);

    // ── SponsorBlock: lewati segmen saat waktunya tiba (sekali per segmen, bisa dibatalkan) ──
    if (Y.sb) {
      // timeupdate tidak "bubble", tetapi pendengar fase capture di document tetap menerimanya,
      // jadi elemen video yang diganti YouTube tidak perlu dilacak.
      document.addEventListener("timeupdate", (e) => {
        if (!segs.length) return;
        const v = e.target;
        const p = player();
        if (!(v instanceof HTMLVideoElement) || !p || !p.contains(v) || p.classList.contains("ad-showing")) return;
        const t = v.currentTime;
        for (const s of segs) {
          const a = s.segment[0], b = s.segment[1];
          if (t >= a && t < b - 0.5 && !skipped.has(s.UUID)) {
            skipped.add(s.UUID);
            v.currentTime = b;
            toast(W.skipped + (W.cat[s.category] || s.category), W.undo, () => { v.currentTime = a; });
            break;
          }
        }
      }, true);
    }

    // ── Return YouTube Dislike: angka di samping tombol dislike ──
    function dislikes(cur, n, tries) {
      if (cur !== vid) return;
      const btn = document.querySelector("ytd-watch-metadata dislike-button-view-model button, ytd-watch-metadata #segmented-dislike-button button");
      if (!btn) { if (tries < 20) setTimeout(() => dislikes(cur, n, tries + 1), 500); return; }
      let s = btn.querySelector("ovner-ryd");
      if (!s) {
        s = document.createElement("ovner-ryd");
        s.style.cssText = "margin-left:6px;font:inherit;color:inherit;white-space:nowrap";
        btn.append(s);
        // Tombol hanya-ikon dibuat bulat sempit oleh YouTube: jadikan tombol ikon+teks.
        if (btn.classList.contains("yt-spec-button-shape-next--icon-button")) {
          btn.classList.remove("yt-spec-button-shape-next--icon-button");
          btn.classList.add("yt-spec-button-shape-next--icon-leading");
        }
      }
      let text = String(n);
      try { text = new Intl.NumberFormat(ID ? "id" : "en", { notation: "compact", maximumFractionDigits: 1 }).format(n); } catch (e) {}
      s.textContent = text;
    }

    // ── audio asli (bukan sulih suara otomatis) ──
    // Data trek audio pemutar YouTube tidak terdokumentasi; dibaca bertingkat dan hanya
    // bertindak bila tepat satu trek yang cocok, supaya tidak salah pilih.
    function trackStrings(t) {
      const out = [];
      const add = (v) => { if (typeof v === "string" && v.length < 300) out.push(v); };
      try {
        for (const v of Object.values(t)) {
          add(v);
          if (v && typeof v === "object") for (const w of Object.values(v)) add(w);
        }
        if (typeof t.getLanguageInfo === "function") { const li = t.getLanguageInfo(); if (li && typeof li.getName === "function") add(li.getName()); }
      } catch (e) {}
      return out;
    }
    function trackDefault(t) {
      try {
        for (const v of Object.values(t)) {
          if (v && typeof v === "object" && v.audioIsDefault === true) return true;
        }
        return t.audioIsDefault === true;
      } catch (e) { return false; }
    }
    function originalAudio(cur, tries) {
      if (cur !== vid || audioFor === cur) return;
      const p = player();
      const again = () => { if (tries < 10) setTimeout(() => originalAudio(cur, tries + 1), 1000); };
      if (!p || typeof p.getAvailableAudioTracks !== "function" || typeof p.setAudioTrack !== "function") return again();
      let tracks = [];
      try { tracks = p.getAvailableAudioTracks() || []; } catch (e) { return again(); }
      if (tracks.length < 2) { if (tracks.length === 0) again(); else audioFor = cur; return; }
      audioFor = cur;
      const tiers = [
        (t) => trackStrings(t).some((s) => s.includes("acont=original")),
        (t) => trackStrings(t).some((s) => /\b(original|asli)\b/i.test(s)),
        trackDefault,
      ];
      let pick = null;
      for (const test of tiers) {
        const hit = tracks.filter((t) => { try { return test(t); } catch (e) { return false; } });
        if (hit.length === 1) { pick = hit[0]; break; }
        if (hit.length > 1) break; // ragu: jangan ubah apa pun
      }
      if (!pick) return;
      let now = null;
      try { now = typeof p.getAudioTrack === "function" ? p.getAudioTrack() : null; } catch (e) {}
      const key = (t) => (t && (typeof t.id === "string" ? t.id : trackStrings(t).join("|"))) || "";
      if (now && key(now) === key(pick)) return;
      try {
        p.setAudioTrack(pick);
        toast(W.orig);
        post({ t: "yt-api", q: 0, k: "log", m: "audio asli dipilih" });
      } catch (e) {}
    }

    // ── tombol "Putar di pemutar ringan" (mpv) ──
    function svgIcon() {
      const NS = "http://www.w3.org/2000/svg";
      const svg = document.createElementNS(NS, "svg");
      svg.setAttribute("viewBox", "0 0 36 36");
      svg.setAttribute("width", "100%");
      svg.setAttribute("height", "100%");
      const path = document.createElementNS(NS, "path");
      path.setAttribute("fill", "#fff");
      path.setAttribute("fill-rule", "evenodd");
      path.setAttribute("d", "M9 10h18a1 1 0 0 1 1 1v13a1 1 0 0 1-1 1H9a1 1 0 0 1-1-1V11a1 1 0 0 1 1-1zm1 2v11h16V12zm5.5 2.5l5.5 3-5.5 3z");
      svg.append(path);
      return svg;
    }
    function mpvButton() {
      const p = player();
      const rc = p && p.querySelector(".ytp-right-controls");
      if (!rc || rc.querySelector("#ovner-mpv")) return;
      const b = document.createElement("button");
      b.id = "ovner-mpv";
      b.className = "ytp-button";
      b.title = W.mpv;
      b.setAttribute("aria-label", W.mpv);
      b.append(svgIcon());
      b.addEventListener("click", (e) => {
        e.stopPropagation();
        const pl = player();
        let v = vid;
        try { const d = pl && pl.getVideoData && pl.getVideoData(); if (d && VID.test(d.video_id || "")) v = d.video_id; } catch (er) {}
        if (!VID.test(v)) return;
        const el = mainVideo();
        const at = el && isFinite(el.currentTime) ? Math.floor(el.currentTime) : 0;
        try { if (pl && pl.pauseVideo) pl.pauseVideo(); else if (el) el.pause(); } catch (er) {}
        toast(W.mpvStart);
        post({ t: "yt-mpv", v, at });
      });
      rc.prepend(b);
    }

    // ── DeArrow: judul hasil komunitas menggantikan judul umpan klik ──
    const daTitles = new Map(); // id → judul DeArrow ("" = tidak ada)
    const daAsked = new Set();
    let daBusy = false;
    const idOf = (href) => { const m = /[?&]v=([A-Za-z0-9_-]{11})/.exec(href || ""); return m ? m[1] : ""; };
    // Elemen terdalam yang hanya berisi teks judul.
    function textHost(e) {
      while (e && e.children.length === 1) e = e.firstElementChild;
      return e && e.children.length === 0 && e.textContent.trim() ? e : null;
    }
    // Elemen yang didaur ulang YouTube untuk video lain: tanda lama dibuang. Bila teksnya masih
    // judul DeArrow video lama (YouTube tidak menulis ulang), dipulihkan dari atribut title
    // tautannya.
    function recycled(el, id, a) {
      const mark = el.getAttribute("data-ovner-da");
      if (!mark || mark === id) return;
      el.removeAttribute("data-ovner-da");
      el.removeAttribute("title");
      const real = a && a.getAttribute("title");
      if (el.textContent === daTitles.get(mark) && real) el.textContent = real;
    }
    function applyTitle(el, id, a) {
      recycled(el, id, a);
      const t = daTitles.get(id);
      if (!t || el.getAttribute("data-ovner-da") === id) return;
      el.title = el.textContent.trim();
      el.textContent = t;
      el.setAttribute("data-ovner-da", id);
    }
    function dearrow() {
      const want = [];
      const links = document.querySelectorAll("a#video-title-link, a#video-title, a.yt-lockup-metadata-view-model-wiz__title, a.yt-lockup-metadata-view-model__title");
      for (const a of links) {
        const id = idOf(a.getAttribute("href"));
        if (!id) continue;
        const el = textHost(a);
        if (!el) continue;
        if (daTitles.has(id)) applyTitle(el, id, a);
        else {
          recycled(el, id, a);
          if (!daAsked.has(id)) want.push(id);
        }
      }
      if (vid) {
        const h = document.querySelector("ytd-watch-metadata #title h1 yt-formatted-string");
        if (h && h.children.length === 0) { if (daTitles.has(vid)) applyTitle(h, vid, null); else { recycled(h, vid, null); if (!daAsked.has(vid)) want.unshift(vid); } }
      }
      if (daBusy || !want.length) return;
      const ids = [...new Set(want)].slice(0, 30);
      for (const id of ids) daAsked.add(id);
      daBusy = true;
      // Jaga-jaga bila jawaban tidak pernah datang (tab berpindah, Ovner sibuk).
      const guard = setTimeout(() => { daBusy = false; }, 30000);
      api({ k: "da", ids }, (m) => {
        clearTimeout(guard);
        daBusy = false;
        for (const id of ids) daTitles.set(id, m && typeof m[id] === "string" ? m[id] : "");
        if (daTitles.size > 3000) { daTitles.clear(); daAsked.clear(); }
        dearrow();
      });
    }

    if (Y.mpv || Y.dearrow) watch(1000, () => { if (Y.mpv) mpvButton(); if (Y.dearrow) dearrow(); });
  }
})();
