// GlideDesk — Copyright (C) 2026 GlideDesk Contributors. GPL-3.0, see LICENSE.
// ReZume producer: what is in use in the app in front, offered to the partner as
// rz.offer. Ported from TwinDesk mac/activity.js + shared/docfind.js + the
// detect/stabilize/offer loop in shared/rezume.js. One osascript look: the
// frontmost app from NSWorkspace (nothing to allow); a browser's tab from the
// browser itself (macOS asks once per browser, "GlideDesk wants to control…");
// any other app's document from its window's AXDocument through System Events
// (Accessibility + System Events Automation, asked once). A window that names a
// picture, video or PDF: Spotlight finds it (mdfind; the one used most lately).
// Nothing runs before ReZume is on and a partner is connected.
//
// Deliberate omissions versus TwinDesk:
//  - kind 'window' offers: the receiver has no window hand-off (reZume take
//    handles web/doc/app only), so an app in front offers nothing.
//  - browsertabs.js fallbacks (Chromium History sqlite, Firefox mozLz4
//    session): only used when the JXA tab read fails; Firefox then offers
//    nothing instead of its tab.
//  - video position hand-off (mediapos): the receiver opens the URL as-is.

#[cfg(target_os = "macos")]
mod impl_ {
    use std::collections::HashMap;
    use std::io::{Read, Write};
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    use tauri::AppHandle;

    use crate::network::{NetworkManager, WireMessage};
    use crate::state::{AppState, RezumeItem};

    const POLL_MS: u64 = 1500;
    const STABLE_MS: u64 = 2500; // in front this long before it's offered
    const TTL_MS: u64 = 10 * 60 * 1000; // an offer this old without being seen again is gone

    // The frontmost app, its browser tab, and its window's document. argv[0] is '1' when
    // documents are wanted (the setting asks for the window's AXDocument too).
    const ACTIVITY: &str = r#"
ObjC.import('AppKit');
function run(argv) {
  const docs = argv[0] === '1';
  const chromiums = ["com.google.Chrome","com.google.Chrome.beta","com.microsoft.edgemac","com.brave.Browser","com.vivaldi.Vivaldi","com.operasoftware.Opera","company.thebrowser.Browser","org.chromium.Chromium"];
  const fa = $.NSWorkspace.sharedWorkspace.frontmostApplication;
  if (!fa || fa.isNil()) return 'null';
  const id = ObjC.unwrap(fa.bundleIdentifier) || '';
  const out = { id: id, name: ObjC.unwrap(fa.localizedName) || '', pid: fa.processIdentifier, path: fa.bundleURL.isNil() ? '' : ObjC.unwrap(fa.bundleURL.path) || '' };
  if (/^(com\.apple\.(finder|dock|loginwindow|systemuiserver|controlcenter|notificationcenterui|Spotlight|systempreferences)|org\.macshare\.|com\.glidedesk\.)/.test(id)) { out.skip = true; return JSON.stringify(out); }
  try {
    if (/^com\.apple\.Safari/.test(id)) {
      const t = Application(id).windows[0].currentTab;
      out.url = t.url(); out.title = t.name(); out.browser = true;
    } else if (chromiums.indexOf(id) >= 0) {
      const t = Application(id).windows[0].activeTab;
      out.url = t.url(); out.title = t.title(); out.browser = true;
    }
  } catch (e) { out.err = String(e); out.browser = true; }
  if (!out.url && (docs || /firefox|librewolf|zen/i.test(id))) {
    try {
      const p = Application('System Events').processes.whose({ unixId: out.pid })[0];
      const w = p.windows[0];
      out.title = out.title || w.name();
      if (docs) { try { out.doc = w.attributes.byName('AXDocument').value(); } catch (e) {} }
    } catch (e) { out.serr = String(e); }
  }
  return JSON.stringify(out);
}"#;

    // An app's own icon, 64 px PNG in base64. Not a by-extension icon: on macOS that goes
    // by the extension alone, so every .app got the blank app icon.
    const ICON: &str = r#"
ObjC.import('AppKit');
function run(argv) {
  let file = argv[0];
  if (file.charAt(0) !== '/') {
    const u = $.NSWorkspace.sharedWorkspace.URLForApplicationWithBundleIdentifier(file);
    if (!u || u.isNil()) return '';
    file = ObjC.unwrap(u.path);
  }
  const img = $.NSWorkspace.sharedWorkspace.iconForFile(file);
  const rep = $.NSBitmapImageRep.alloc.initWithBitmapDataPlanesPixelsWidePixelsHighBitsPerSampleSamplesPerPixelHasAlphaIsPlanarColorSpaceNameBytesPerRowBitsPerPixel(null, 64, 64, 8, 4, true, false, 'NSDeviceRGBColorSpace', 0, 0);
  $.NSGraphicsContext.saveGraphicsState;
  $.NSGraphicsContext.setCurrentContext($.NSGraphicsContext.graphicsContextWithBitmapImageRep(rep));
  img.drawInRectFromRectOperationFraction($.NSMakeRect(0, 0, 64, 64), $.NSMakeRect(0, 0, 0, 0), 2, 1);
  $.NSGraphicsContext.restoreGraphicsState;
  return rep.representationUsingTypeProperties(4, $({})).base64EncodedStringWithOptions(0).js;
}"#;

    // ---- process helpers ----------------------------------------------------

    /// Run a binary, optionally feeding it stdin, and read its output; kill past
    /// the deadline. None on any failure.
    fn run_timed(bin: &str, args: &[String], stdin: Option<&str>, timeout_ms: u64) -> Option<String> {
        let mut child = Command::new(bin)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        if let Some(s) = stdin {
            child.stdin.as_mut()?.write_all(s.as_bytes()).ok()?;
        }
        child.stdin.take();
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let status = loop {
            match child.try_wait() {
                Ok(Some(s)) => break s,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(_) => return None,
            }
        };
        if !status.success() {
            return None;
        }
        let mut s = String::new();
        if let Some(mut out) = child.stdout.take() {
            out.read_to_string(&mut s).ok()?;
        }
        Some(s)
    }

    fn jxa(script: &str, argv: &str, timeout_ms: u64) -> Option<String> {
        run_timed(
            "/usr/bin/osascript",
            &[
                "-l".into(),
                "JavaScript".into(),
                "-e".into(),
                script.to_string(),
                argv.to_string(),
            ],
            None,
            timeout_ms,
        )
    }

    // ---- caches (the ones that outlive a single detect) ----------------------

    // bundle id → its .app, for its icon
    static PATHS: Mutex<Option<HashMap<String, String>>> = Mutex::new(None);
    // the last title Spotlight was asked about: the window keeps showing it
    static NAMED: Mutex<(String, Option<String>)> = Mutex::new((String::new(), None));

    // ---- pure text helpers (ported from shared/docfind.js / browsertabs.js) ---

    /// Direction marks, zero-width spaces and joiners, BOM; whitespace to one space.
    fn clean(t: &str) -> String {
        t.chars()
            .filter(|c| {
                !matches!(
                    c,
                    '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2069}' | '\u{FEFF}'
                )
            })
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// A picture, video, audio or PDF: what a viewer or player shows by its file's name.
    fn is_media(name: &str) -> bool {
        let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
        matches!(
            ext.as_str(),
            "pdf" | "jpg" | "jpeg" | "png" | "gif" | "webp" | "heic" | "heif" | "avif" | "bmp" | "tif"
                | "tiff" | "raw" | "cr2" | "cr3" | "nef" | "arw" | "dng" | "svg" | "mp4" | "m4v"
                | "mkv" | "webm" | "mov" | "avi" | "wmv" | "flv" | "mpg" | "mpeg" | "ts" | "m2ts"
                | "3gp" | "ogv" | "mp3" | "m4a" | "aac" | "flac" | "wav" | "ogg" | "opus" | "wma"
                | "alac"
        )
    }

    /// The file names a title shows: "IMG_0042.jpg - Photos", "report.odt - LibreOffice
    /// Writer". A bare domain (report.com) is a link, not a file.
    fn title_names(title: &str) -> Vec<String> {
        let t = clean(title);
        let chars: Vec<char> = t.chars().collect();
        let mut out: Vec<String> = Vec::new();
        let mut last = 0usize;
        let mut i = 0usize;
        while i < chars.len() {
            // a separator: one of - — – | • · surrounded by whitespace
            let c = chars[i];
            if matches!(c, '-' | '—' | '–' | '|' | '•' | '·')
                && i > 0
                && chars[i - 1] == ' '
                && i + 1 < chars.len()
                && chars[i + 1] == ' '
            {
                out.push(chars[last..i].iter().collect::<String>());
                i += 2;
                last = i;
                continue;
            }
            i += 1;
        }
        out.push(chars[last..].iter().collect());
        out.into_iter().filter_map(clean_segment).collect()
    }

    fn clean_segment(seg: String) -> Option<String> {
        // a leading *• (unsaved / bullet)
        let mut part = seg
            .trim_start_matches(|c: char| c == '*' || c == '•')
            .trim_start()
            .to_string();
        // a trailing [mark], like [unsaved]
        if let Some(b) = part.rfind('[') {
            if part[b..].ends_with(']') && !part[b + 1..].contains(']') {
                part = part[..b].trim_end().to_string();
            }
        }
        part = part.trim().to_string();
        let dot = part.rfind('.')?;
        let name = &part[..dot];
        let ext = &part[dot + 1..];
        if name.is_empty() || !(1..=240).contains(&name.chars().count()) {
            return None;
        }
        if name
            .bytes()
            .any(|b| matches!(b, b'\\' | b'/' | b':' | b'*' | b'?' | b'"' | b'<' | b'>' | b'|'))
        {
            return None;
        }
        if !(2..=5).contains(&ext.chars().count()) {
            return None;
        }
        if !ext.chars().all(|c| c.is_ascii_alphanumeric()) {
            return None;
        }
        // a bare domain is a link, not a file
        let domain = matches!(
            ext.to_ascii_lowercase().as_str(),
            "com" | "org" | "net" | "io" | "dev" | "app"
        ) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
        if domain {
            return None;
        }
        Some(part)
    }

    /// "Page - Google Chrome" → ("Page", "Google Chrome"); Edge's profile ("- Personal")
    /// goes too. Slashes are stripped first (file names in titles).
    fn split_title(t: &str) -> (String, String) {
        let s = clean(&t.replace('/', ""));
        for sep in [" - ", " — ", " – "] {
            if let Some(pos) = s.rfind(sep) {
                let before = &s[..pos];
                let after = &s[pos + sep.len()..];
                if before
                    .chars()
                    .last()
                    .map(|c| !c.is_whitespace())
                    .unwrap_or(false)
                    && !after.contains(['-', '—', '–'])
                {
                    let app = after.trim().to_string();
                    let mut p = before.trim().to_string();
                    for prof in ["Personal", "Work", "School", "Guest"] {
                        if let Some(q) = p.rfind(&format!(" - {}", prof)) {
                            p = p[..q].trim_end().to_string();
                        }
                    }
                    if let Some(q) = p.rfind(" - Profile ") {
                        let tail = p[q + " - Profile ".len()..].trim_end();
                        if !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()) {
                            p = p[..q].trim_end().to_string();
                        }
                    }
                    return (p, app);
                }
            }
        }
        (s, String::new())
    }

    /// file:///Users/me/a%20b.pdf → /Users/me/a b.pdf (darwin). '' for anything else.
    fn file_url_path_darwin(u: &str) -> String {
        let s = u.trim();
        let lower = s.to_ascii_lowercase();
        if !lower.starts_with("file:") {
            return String::new();
        }
        let after_scheme = &s["file:".len()..];
        let (host, path_part) = if let Some(rest) = after_scheme.strip_prefix("//") {
            let at = rest.find('/').unwrap_or(rest.len());
            (&rest[..at], &rest[at..])
        } else {
            let at = after_scheme.find('/').unwrap_or(after_scheme.len());
            ("", &after_scheme[at..])
        };
        if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
            return String::new();
        }
        let decoded = percent_decode(path_part);
        if decoded.starts_with('/') {
            decoded
        } else {
            String::new()
        }
    }

    fn percent_decode(s: &str) -> String {
        let b: Vec<u8> = s.bytes().collect();
        let mut out: Vec<u8> = Vec::with_capacity(b.len());
        let mut i = 0usize;
        while i < b.len() {
            if b[i] == b'%' && i + 2 < b.len() {
                let h = (b[i + 1] as char).to_digit(16);
                let l = (b[i + 2] as char).to_digit(16);
                if let (Some(h), Some(l)) = (h, l) {
                    out.push((h * 16 + l) as u8);
                    i += 3;
                    continue;
                }
            }
            out.push(b[i]);
            i += 1;
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    /// "Not authorized to send Apple events" (-1743): Automation was refused for that app.
    fn refused(e: Option<&str>) -> bool {
        let s = e.unwrap_or("").to_ascii_lowercase();
        s.contains("-1743") || s.contains("not authori") || s.contains("not allowed assistive")
    }

    // ---- Spotlight ----------------------------------------------------------

    /// A file of this name Spotlight knows, the one used most lately (several:
    /// the newest by use, then by change).
    fn mdfind(name: &str) -> Option<String> {
        let mut esc = String::new();
        for c in name.chars() {
            if c == '"' || c == '\\' || c == '*' {
                esc.push('\\');
            }
            esc.push(c);
        }
        let q = format!("kMDItemFSName == \"{}\"c", esc);
        let out = run_timed("/usr/bin/mdfind", &[q], None, 3000)?;
        let hits: Vec<String> = out
            .lines()
            .map(|l| l.trim())
            .filter(|p| p.starts_with('/'))
            .take(20)
            .map(|s| s.to_string())
            .collect();
        if hits.len() <= 1 {
            return hits.into_iter().next();
        }
        let mut mdls_args: Vec<String> = vec![
            "-raw".to_string(),
            "-name".to_string(),
            "kMDItemLastUsedDate".to_string(),
        ];
        mdls_args.extend(hits.iter().cloned());
        let used_raw = run_timed("/usr/bin/mdls", &mdls_args, None, 3000).unwrap_or_default();
        let used: Vec<u128> = used_raw.split('\0').map(|v| parse_used(v.trim())).collect();
        let mut order: Vec<(String, u128, u128)> = Vec::new();
        for (i, p) in hits.iter().enumerate() {
            let m = match std::fs::metadata(p).ok().and_then(|m| m.modified().ok()) {
                Some(t) => t.elapsed().map(|d| d.as_millis()).unwrap_or(0),
                None => 0,
            };
            if m == 0 {
                continue; // the JS filters these too: no change time, no ordering
            }
            order.push((p.clone(), used.get(i).copied().unwrap_or(0), m));
        }
        order.sort_by(|a, b| a.1.cmp(&b.1).reverse().then(a.2.cmp(&b.2).reverse()));
        order.into_iter().map(|(p, _, _)| p).next()
    }

    /// mdls raw dates read as "Tue Mar 04 15:04:05 2025 +0000".
    fn parse_used(v: &str) -> u128 {
        let v = v.trim();
        if v.is_empty() {
            return 0;
        }
        if let Ok(dt) = chrono::DateTime::parse_from_str(v, "%a %b %e %H:%M:%S %Y %z") {
            return dt.timestamp_millis().max(0) as u128;
        }
        if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(v, "%a %b %e %H:%M:%S %Y") {
            return dt.and_utc().timestamp_millis().max(0) as u128;
        }
        0
    }

    /// The file the title names that Spotlight finds, the one used most lately.
    fn by_title(app: &str, title: &str) -> Option<String> {
        let key = format!("{}\n{}", app, title);
        {
            let n = NAMED.lock().unwrap_or_else(|e| e.into_inner());
            if n.0 == key {
                return n.1.clone().filter(|f| Path::new(f).exists());
            }
        }
        let mut file = None;
        for n in title_names(title).into_iter().filter(|n| is_media(n)) {
            if let Some(f) = mdfind(&n) {
                file = Some(f);
                break;
            }
        }
        let mut n = NAMED.lock().unwrap_or_else(|e| e.into_inner());
        *n = (key, file.clone());
        file
    }

    // ---- detect -------------------------------------------------------------

    #[derive(Debug, Clone, PartialEq)]
    enum Det {
        Web {
            url: String,
            title: String,
            app: String,
            app_name: String,
        },
        Doc {
            path: String,
            title: String,
            app: String,
            app_name: String,
        },
    }

    impl Det {
        fn key(&self) -> String {
            match self {
                Det::Web { url, .. } => format!("web {}", url),
                Det::Doc { path, .. } => format!("doc {}", path),
            }
        }
        fn app(&self) -> &str {
            match self {
                Det::Web { app, .. } | Det::Doc { app, .. } => app,
            }
        }
    }

    #[derive(Debug, Default, Clone)]
    struct Jxa {
        id: Option<String>,
        name: Option<String>,
        path: Option<String>,
        url: Option<String>,
        title: Option<String>,
        doc: Option<String>,
        err: Option<String>,
        serr: Option<String>,
        browser: bool,
        skip: bool,
    }

    fn parse_jxa(out: Option<&str>) -> Option<Jxa> {
        let s = out.map(|s| s.trim()).filter(|s| !s.is_empty())?;
        let v: serde_json::Value = serde_json::from_str(s).ok()?;
        if v.is_null() {
            return None;
        }
        let g = |k: &str| v.get(k).and_then(|x| x.as_str()).map(|s| s.to_string());
        let x = Jxa {
            id: g("id"),
            name: g("name"),
            path: g("path").filter(|s| !s.is_empty()),
            url: g("url"),
            title: g("title"),
            doc: g("doc"),
            err: g("err"),
            serr: g("serr"),
            browser: v.get("browser").and_then(|b| b.as_bool()).unwrap_or(false),
            skip: v.get("skip").and_then(|b| b.as_bool()).unwrap_or(false),
        };
        if x.id.as_deref().unwrap_or("").is_empty() {
            return None;
        }
        Some(x)
    }

    /// What is in front: a browser's link, a document a window shows, or nothing
    /// off-erable (apps: no window hand-off on the receiving side).
    fn detect(docs: bool) -> Option<Det> {
        let out = jxa(ACTIVITY, if docs { "1" } else { "0" }, 5000)?;
        let x = parse_jxa(Some(&out))?;
        if x.skip {
            return None;
        }
        let app = x.id.clone().unwrap_or_default();
        let app_name = x.name.clone().unwrap_or_default();
        if let Some(p) = &x.path {
            if let Ok(mut paths) = PATHS.lock() {
                paths.get_or_insert_with(HashMap::new).insert(app.clone(), p.clone());
            }
        }
        let firefox = ["firefox", "librewolf", "zen"]
            .iter()
            .any(|k| app.to_ascii_lowercase().contains(k));
        if x.browser || firefox {
            if refused(x.err.as_deref()) {
                log::warn!(
                    "[ReZume] no offer: let GlideDesk control {} to offer its tabs — System Settings › Privacy & Security › Automation › GlideDesk",
                    app_name
                );
                return None;
            }
            let url = x.url.unwrap_or_default();
            if !url.is_empty() {
                let local = file_url_path_darwin(&url);
                if !local.is_empty() && Path::new(&local).exists() {
                    // a PDF in the browser: the file, not the link
                    let title = base_name(&local);
                    return Some(Det::Doc {
                        path: local,
                        title,
                        app,
                        app_name,
                    });
                }
                let (page, _) = split_title(x.title.as_deref().unwrap_or(""));
                let title = if page.is_empty() {
                    x.title.unwrap_or_else(|| url.clone())
                } else {
                    page
                };
                return Some(Det::Web { url, title, app, app_name });
            }
            return None; // no tab read (and no browsertabs fallback in this port)
        }
        if refused(x.serr.as_deref()) {
            log::warn!(
                "[ReZume] no offer: let GlideDesk control System Events to offer documents — System Settings › Privacy & Security › Automation › GlideDesk"
            );
            return None;
        }
        if let Some(d) = &x.doc {
            if d.starts_with("file://") {
                let p = file_url_path_darwin(d);
                if !p.is_empty() {
                    return Some(Det::Doc {
                        path: p.clone(),
                        title: base_name(&p),
                        app,
                        app_name,
                    });
                }
            }
        }
        if docs {
            if let Some(t) = &x.title {
                if let Some(f) = by_title(&app, &clean(t)) {
                    return Some(Det::Doc {
                        path: f.clone(),
                        title: base_name(&f),
                        app,
                        app_name,
                    });
                }
            }
        }
        None
    }

    fn base_name(p: &str) -> String {
        p.rsplit('/').next().unwrap_or(p).to_string()
    }

    // ---- the offer side -----------------------------------------------------

    /// The app's icon, 64 px PNG as a data URL ('' when it can't be drawn).
    fn icon_of(app: &str) -> Option<String> {
        let known = PATHS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(|m| m.get(app).cloned());
        let p = if let Some(p) = known {
            p
        } else if (1..=200).contains(&app.chars().count())
            && app
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        {
            app.to_string()
        } else {
            return None;
        };
        let out = jxa(ICON, &p, 5000)?;
        let b64 = out.trim();
        if b64.len() >= 100
            && b64
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'/' | b'='))
        {
            Some(format!("data:image/png;base64,{}", b64))
        } else {
            None
        }
    }

    fn now_ms() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    fn offer_id() -> String {
        let b: [u8; 8] = rand::random();
        b.iter().map(|x| format!("{:02x}", x)).collect()
    }

    fn make_item(det: &Det, icon: Option<String>) -> RezumeItem {
        let at = now_ms();
        let id = offer_id();
        match det {
            Det::Web { url, title, .. } => RezumeItem {
                id,
                item_type: "web".into(),
                title: title.clone(),
                url: Some(url.clone()),
                icon,
                at,
                ..Default::default()
            },
            Det::Doc { path, .. } => {
                let name = base_name(path);
                let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
                RezumeItem {
                    id,
                    item_type: "doc".into(),
                    title: name.clone(),
                    path: Some(path.clone()),
                    name: Some(name),
                    size: Some(size),
                    icon,
                    at,
                    ..Default::default()
                }
            }
        }
    }

    // ---- the loop -----------------------------------------------------------

    struct Out {
        key: String,
        seen_at: u64,
    }
    struct Seen {
        key: String,
        since: u64,
    }

    /// Whether a stable detection is ready to be offered now: it has been in
    /// front this long (a fresh one stabilizes first) and is not the one
    /// already offered (that is only refreshed, not re-sent).
    fn offer_ready(seen: &Option<Seen>, out: &Option<Out>, key: &str, now: u64) -> bool {
        if out.as_ref().map(|o| o.key.as_str()) == Some(key) {
            return false;
        }
        match seen {
            Some(s) if s.key == key => now.saturating_sub(s.since) >= STABLE_MS,
            _ => false,
        }
    }

    pub fn start(_handle: AppHandle, state: AppState, network: NetworkManager) {
        tauri::async_runtime::spawn(async move {
            let mut out: Option<Out> = None;
            let mut seen: Option<Seen> = None;
            loop {
                tokio::time::sleep(Duration::from_millis(POLL_MS)).await;
                let (on, web, docs, has_peer) = {
                    let s = state.inner.read();
                    // the same "a partner is here" test the KVM loop uses: reZume
                    // offers ride the ordinary two-computer desk, not just the mesh.
                    let has_peer = s.client.is_some()
                        || s.peer.is_some()
                        || !s.clients.is_empty()
                        || s.link.state == "connected"
                        || s.mesh.active;
                    (s.rezume.on && s.rezume.send, s.rezume.web, s.rezume.docs, has_peer)
                };
                if !on || !has_peer {
                    out = None;
                    seen = None;
                    continue;
                }
                let now = now_ms();
                // An offer that stopped being seen is gone: its refresh stops,
                // and the next detect re-offers it after stabilizing again.
                if let Some(o) = &out {
                    if now.saturating_sub(o.seen_at) > TTL_MS {
                        out = None;
                        seen = None;
                    }
                }
                let det = match tokio::task::spawn_blocking(move || detect(docs)).await {
                    Ok(d) => d,
                    Err(_) => continue,
                };
                let Some(det) = det else {
                    seen = None;
                    continue;
                };
                // what of it goes to the other side, if anything: its tab (the
                // link, never the window), its document. Apps offer nothing:
                // there is no window hand-off on the receiving side.
                let offerable = match &det {
                    Det::Web { .. } => web,
                    Det::Doc { .. } => docs,
                };
                if !offerable {
                    seen = None;
                    continue;
                }
                let key = det.key();
                if out.as_ref().map(|o| o.key.clone()) == Some(key.clone()) {
                    out = out.map(|mut o| {
                        o.seen_at = now;
                        o
                    });
                    continue;
                }
                if offer_ready(&seen, &out, &key, now) {
                    seen = None;
                    let detc = det.clone();
                    let item = tokio::task::spawn_blocking(move || {
                        let icon = icon_of(detc.app());
                        make_item(&detc, icon)
                    })
                    .await
                    .unwrap_or_else(|_| make_item(&det, None));
                    network
                        .send_packet(WireMessage {
                            t: "rz.offer".to_string(),
                            id: Some(item.id.clone()),
                            rezume_item: Some(item),
                            ..Default::default()
                        })
                        .await;
                    log::info!("[ReZume] offered {}", key);
                    out = Some(Out {
                        key: key.clone(),
                        seen_at: now_ms(),
                    });
                } else {
                    // a new key starts stabilizing now; the same one keeps its
                    // original start (the window is not reset by every poll)
                    if seen.as_ref().map(|s| s.key.as_str()) != Some(key.as_str()) {
                        seen = Some(Seen {
                            key: key.clone(),
                            since: now,
                        });
                    }
                }
            }
        });
    }

    // ---- tests ---------------------------------------------------------------

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn clean_strips_zero_width_and_collapses_space() {
            assert_eq!(clean("a\u{200B}b\u{FEFF} c  d"), "ab c d");
            assert_eq!(clean(""), "");
        }

        #[test]
        fn title_names_find_media_not_domains() {
            assert_eq!(
                title_names("report.odt - LibreOffice Writer"),
                vec!["report.odt".to_string()]
            );
            assert_eq!(
                title_names("IMG_0042.jpg - Photos"),
                vec!["IMG_0042.jpg".to_string()]
            );
            // *notes.txt: the unsaved mark goes
            assert_eq!(title_names("*notes.txt - Mousepad"), vec!["notes.txt".to_string()]);
            // a bare domain is not a file
            assert_eq!(title_names("example.com - Safari"), Vec::<String>::new());
            // no extension: nothing
            assert_eq!(title_names("Page - Google Chrome"), Vec::<String>::new());
        }

        #[test]
        fn is_media_covers_common_extensions() {
            assert!(is_media("a.pdf"));
            assert!(is_media("a.MP4"));
            assert!(is_media("a.ts"));
            assert!(!is_media("a.rs"));
            assert!(!is_media("noext"));
        }

        #[test]
        fn split_title_takes_the_last_separator() {
            assert_eq!(
                split_title("Page - Google Chrome"),
                ("Page".into(), "Google Chrome".into())
            );
            // the dash in the app side keeps the earlier separator winning
            assert_eq!(
                split_title("a — b – c"),
                ("a — b".to_string(), "c".to_string())
            );
            // Edge's profile name goes
            assert_eq!(
                split_title("Page - Personal - Microsoft Edge"),
                ("Page".into(), "Microsoft Edge".into())
            );
            assert_eq!(
                split_title("PlainTitle"),
                ("PlainTitle".into(), String::new())
            );
        }

        #[test]
        fn file_url_path_darwin_decodes_local_only() {
            assert_eq!(
                file_url_path_darwin("file:///Users/me/a%20b.pdf"),
                "/Users/me/a b.pdf"
            );
            assert_eq!(file_url_path_darwin("file://localhost/x.pdf"), "/x.pdf");
            assert_eq!(file_url_path_darwin("file://other/x.pdf"), "");
            assert_eq!(file_url_path_darwin("https://x.example/a"), "");
            assert_eq!(file_url_path_darwin("about:blank"), "");
        }

        #[test]
        fn refused_matches_automation_denials() {
            assert!(refused(Some(
                "execution error: … Not authorized to send Apple events (Error Number: -1743)"
            )));
            assert!(refused(Some("not authorised to control")));
            assert!(!refused(Some("windows: no such object")));
            assert!(!refused(None));
        }

        #[test]
        fn parse_jxa_shapes() {
            let v = parse_jxa(Some(
                r#"{"id":"com.apple.Safari","name":"Safari","pid":9,"path":"/Applications/Safari.app","url":"https://x.example","title":"X","browser":true}"#,
            ));
            let v = v.expect("parses");
            assert!(v.browser);
            assert_eq!(v.id.as_deref(), Some("com.apple.Safari"));

            let s = parse_jxa(Some(r#"{"id":"com.apple.finder","skip":true}"#));
            assert!(s.expect("parses").skip);

            assert!(parse_jxa(Some("null")).is_none());
            assert!(parse_jxa(Some("")).is_none());
            assert!(parse_jxa(None).is_none());
            // no id: not an app
            assert!(parse_jxa(Some(r#"{"name":"x"}"#)).is_none());
        }

        #[test]
        fn offer_ready_stabilizes_then_fires() {
            let out: Option<Out> = None;
            assert!(!offer_ready(&None, &out, "web u", 1000));
            let seen = Some(Seen {
                key: "web u".into(),
                since: 1000,
            });
            assert!(!offer_ready(
                &seen,
                &out,
                "web u",
                1000 + STABLE_MS - 1
            ));
            assert!(offer_ready(&seen, &out, "web u", 1000 + STABLE_MS));
            // a different key never fires on this seen
            assert!(!offer_ready(&None, &out, "doc p", 1000 + STABLE_MS));
            // already offered: refreshed, not re-sent
            let out2 = Some(Out {
                key: "web u".into(),
                seen_at: 0,
            });
            assert!(!offer_ready(&None, &out2, "web u", 999));
        }

        #[test]
        fn det_key_is_stable_identity() {
            let w = Det::Web {
                url: "https://a.example".into(),
                title: "A".into(),
                app: "com.google.Chrome".into(),
                app_name: "Chrome".into(),
            };
            let w2 = Det::Web {
                url: "https://a.example".into(),
                title: "B".into(),
                app: "com.google.Chrome".into(),
                app_name: "Chrome".into(),
            };
            assert_eq!(w.key(), w2.key()); // same tab, retitled: one offer
            let d = Det::Doc {
                path: "/tmp/a.pdf".into(),
                title: "a.pdf".into(),
                app: "x".into(),
                app_name: "X".into(),
            };
            assert_eq!(d.key(), "doc /tmp/a.pdf");
        }
    }
}

#[cfg(target_os = "macos")]
pub use self::impl_::start;

#[cfg(not(target_os = "macos"))]
pub fn start(
    _handle: tauri::AppHandle,
    _state: crate::state::AppState,
    _network: crate::network::NetworkManager,
) {}
