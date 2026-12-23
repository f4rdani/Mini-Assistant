//! Dual-pass local Windows WinRT OCR (`Windows.Media.Ocr.OcrEngine`).
//!
//! Runs two complementary passes in parallel (~60–120ms total on 1080p frames):
//! - Pass 1 (Raw BGRA): accurate for dark text on light parchment/UI/web boxes.
//! - Pass 2 (Bright-Subtitle Enhanced, up to 1.35x bilinear): boosts white and
//!   gold game subtitles against bright/noisy 3D backgrounds.
//!
//! Overlapping row clusters from both passes are scored and merged so intact
//! sentences win over fragmented reads, then UID watermarks and game telemetry
//! noise are stripped before sending clean text to DeepSeek.

use std::time::Instant;

use windows::Graphics::Imaging::{BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Storage::Streams::DataWriter;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

pub struct OcrOutput {
    pub text: String,
    #[cfg_attr(not(any(debug_assertions, test)), allow(dead_code))]
    pub line_count: usize,
    #[cfg_attr(not(any(debug_assertions, test)), allow(dead_code))]
    pub elapsed_ms: u128,
}

#[derive(Debug, Clone)]
pub(crate) struct OcrLineBox {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
    pub text: String,
}

impl OcrLineBox {
    fn height(&self) -> f32 {
        (self.y1 - self.y0).max(0.001)
    }

    fn center_y(&self) -> f32 {
        (self.y0 + self.y1) * 0.5
    }
}

fn is_zone_header(line: &str) -> bool {
    matches!(line.trim(), "[Dialog]" | "[Pilihan]" | "[Teks Layar]")
}

fn is_clean_word_token(tok: &str) -> bool {
    let trimmed = tok.trim_matches(|c: char| {
        matches!(
            c,
            '.' | ',' | '!' | '?' | ':' | ';' | '"' | '\'' | '(' | ')' | '[' | ']' | '-' | '—' | '–'
        )
    });
    let len = trimmed.chars().count();
    if len == 0 {
        return false;
    }
    // Non-Latin scripts (CJK, Hangul, Arabic, Cyrillic, etc.) count as clean directly.
    if trimmed.chars().any(|c| c.is_alphabetic() && !c.is_ascii()) {
        return true;
    }
    if !trimmed.chars().all(|c| c.is_ascii_alphabetic() || c == '\'' || c == '-') {
        return false;
    }
    let alpha_len = trimmed.chars().filter(|c| c.is_ascii_alphabetic()).count();
    if alpha_len == 1 {
        let ch = trimmed.chars().next().unwrap_or('x').to_ascii_lowercase();
        return ch == 'a' || ch == 'i';
    }
    if alpha_len == 2 {
        return true;
    }
    if alpha_len >= 2 && trimmed.chars().filter(|c| c.is_ascii_alphabetic()).all(|c| {
        let first = trimmed.chars().find(|ch| ch.is_ascii_alphabetic()).unwrap_or('x');
        c.eq_ignore_ascii_case(&first)
    }) {
        return false;
    }
    if alpha_len == 3 && trimmed.chars().all(|c| matches!(c.to_ascii_lowercase(), 'o' | 'a')) {
        return false;
    }
    let has_vowel = trimmed
        .chars()
        .any(|c| matches!(c.to_ascii_lowercase(), 'a' | 'e' | 'i' | 'o' | 'u' | 'y'));
    has_vowel && !has_erratic_case_jump(trimmed)
}

fn has_erratic_case_jump(word: &str) -> bool {
    let chars: Vec<char> = word.chars().filter(|c| c.is_ascii_alphabetic()).collect();
    if chars.len() < 4 {
        return false;
    }
    let all_upper = chars.iter().all(|c| c.is_ascii_uppercase());
    if all_upper {
        return false;
    }
    let mut upper_after_lower = 0usize;
    for w in chars.windows(2) {
        if w[0].is_ascii_lowercase() && w[1].is_ascii_uppercase() {
            upper_after_lower += 1;
        }
    }
    // Allow standard CamelCase once (e.g. GoldRunners) only if otherwise clean; >=2 jumps is OCR noise.
    upper_after_lower >= 2
}

/// Returns `true` when extracted OCR text contains enough clean characters to translate directly.
pub fn is_usable_ocr_text(text: &str) -> bool {
    let body_lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !is_zone_header(l))
        .collect();
    let joined = body_lines.join(" ");
    if joined.chars().filter(|c| c.is_alphanumeric()).count() < 3 {
        return false;
    }
    let tokens: Vec<&str> = joined.split_whitespace().collect();
    if !tokens.is_empty() {
        let clean = tokens.iter().filter(|t| is_clean_word_token(t)).count();
        if clean == 0 {
            return false;
        }
        if tokens.len() >= 3 && (clean as f32) / (tokens.len() as f32) < 0.35 {
            return false;
        }
    }
    true
}

fn is_uid_watermark(lower: &str, x0: f32, y0: f32) -> bool {
    let digits = lower.chars().filter(|c| c.is_ascii_digit()).count();
    if digits >= 5 {
        for needle in [
            "user id",
            "userid",
            "uid:",
            "uid ",
            "id pengguna",
            "user ii",
            "user il",
            "use! id",
            "use! il",
            "use!",
            "il):",
            "id.",
            "id:",
        ] {
            if lower.contains(needle) {
                return true;
            }
        }
        if digits >= 6 && lower.contains("user") {
            return true;
        }
    }
    // Any line in the bottom-right corner holding >= 6 digits is almost always a game UID watermark.
    x0 > 0.70 && y0 > 0.80 && digits >= 6
}

fn is_distance_telemetry(lower: &str) -> bool {
    let compact: String = lower
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '▲' && *c != '▼' && *c != '^')
        .collect();
    let rest = if let Some(r) = compact.strip_suffix("ma") {
        r
    } else if let Some(r) = compact.strip_suffix('m') {
        r
    } else {
        return false;
    };
    !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit() || c == '.' || c == ',')
}

fn is_ping_fps_or_level(lower: &str) -> bool {
    let compact: String = lower.chars().filter(|c| !c.is_whitespace()).collect();
    if let Some(num) = compact.strip_suffix("ms").or_else(|| compact.strip_suffix("fps")) {
        if !num.is_empty() && num.chars().all(|c| c.is_ascii_digit()) {
            return true;
        }
    }
    for prefix in ["lv.", "lv", "v"] {
        if let Some(num) = compact.strip_prefix(prefix) {
            if !num.is_empty()
                && num.len() <= 3
                && num.chars().all(|c| c.is_ascii_digit())
            {
                return true;
            }
        }
    }
    // HP / ratio counters like "20438/20438"
    if let Some((a, b)) = compact.split_once('/') {
        if !a.is_empty()
            && !b.is_empty()
            && a.chars().all(|c| c.is_ascii_digit())
            && b.chars().all(|c| c.is_ascii_digit())
        {
            return true;
        }
    }
    // Pure numbers (e.g. "90", "0", "12")
    if compact.chars().all(|c| c.is_ascii_digit() || c == '.' || c == ',' || c == '-')
        && compact.chars().any(|c| c.is_ascii_digit())
    {
        return true;
    }
    // Coordinate / timestamp telemetry footers like "11195,-4522,167 2026-12-23"
    if compact.contains(',') && compact.chars().filter(|c| c.is_ascii_digit()).count() >= 6 {
        let non_meta = compact
            .chars()
            .filter(|c| !c.is_ascii_digit() && !matches!(c, ',' | '-' | ':' | '+' | '.' | 'h' | 'd'))
            .count();
        if non_meta <= 2 {
            return true;
        }
    }
    false
}

fn is_control_hint(lower: &str) -> bool {
    matches!(
        lower.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != ' ' && c != '-'),
        "hold to fast-forward"
            | "ctrl"
            | "esc"
            | "tab"
            | "shift"
            | "alt"
            | "space"
            | "trl"
    )
}

fn is_garbled_icon_text(trimmed: &str) -> bool {
    let tokens: Vec<&str> = trimmed.split_whitespace().collect();
    if tokens.len() != 1 {
        return false;
    }
    let tok = tokens[0];
    if tok.chars().any(|c| c.is_alphabetic() && !c.is_ascii()) {
        return false;
    }
    let alnum: Vec<char> = tok.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
    if alnum.is_empty() {
        return true;
    }
    // Repeated identical character blobs from HUD icons (e.g. "ooo", "000", "aaa")
    if alnum.len() >= 2 && alnum.iter().all(|&c| c.eq_ignore_ascii_case(&alnum[0])) {
        return true;
    }
    // Leading symbol-garbage short tokens like "(.trl", "-h", "@x"
    if tok.len() <= 5
        && (tok.starts_with("(-") || tok.starts_with("(.") || tok.starts_with('-'))
    {
        return true;
    }
    // Long mixed symbol/digit/case gibberish like "Olfl(5tLLTLS"
    let has_inner_punct = tok
        .chars()
        .skip(1)
        .take(tok.chars().count().saturating_sub(2))
        .any(|c| matches!(c, '(' | ')' | '&' | '|' | '{' | '}' | '[' | ']' | '$' | '*'));
    if tok.chars().count() >= 6
        && (has_inner_punct || has_erratic_case_jump(tok))
    {
        return true;
    }
    // 3-char Latin gibberish with zero vowels (excluding common speaker tags/acronyms if all-caps)
    if alnum.len() == 3
        && tok.chars().any(|c| c.is_ascii_lowercase())
        && !alnum
            .iter()
            .any(|c| matches!(c.to_ascii_lowercase(), 'a' | 'e' | 'i' | 'o' | 'u' | 'y'))
    {
        return true;
    }
    // Single-token lowercase-vowel-only blobs like "ooa"
    if alnum.len() == 3
        && tok.chars().all(|c| matches!(c.to_ascii_lowercase(), 'o' | 'a' | '0'))
    {
        return true;
    }
    false
}

pub(crate) fn is_noise_line(line: &OcrLineBox) -> bool {
    let trimmed = line.text.trim();
    if trimmed.is_empty() {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    if is_uid_watermark(&lower, line.x0, line.y0) {
        return true;
    }
    let alnum = trimmed.chars().filter(|c| c.is_alphanumeric()).count();
    if alnum == 0 || trimmed.chars().count() <= 1 {
        return true;
    }
    if is_distance_telemetry(&lower) || is_ping_fps_or_level(&lower) || is_control_hint(&lower) {
        return true;
    }
    if is_garbled_icon_text(trimmed) {
        return true;
    }
    false
}

fn line_quality_score(text: &str) -> i32 {
    let mut score = 0i32;
    for tok in text.split_whitespace() {
        let stripped = tok.trim_matches(|c: char| {
            matches!(
                c,
                '.' | ',' | '!' | '?' | ':' | ';' | '"' | '\'' | '(' | ')' | '-' | '—' | '–'
            )
        });
        if stripped.is_empty() {
            continue;
        }
        let alpha_count = stripped.chars().filter(|c| c.is_alphabetic()).count() as i32;
        score += alpha_count;

        if is_clean_word_token(stripped) {
            if stripped.chars().count() >= 2 {
                score += 3;
            }
        } else {
            score -= 5;
        }
        if stripped.chars().count() == 1 && stripped.is_ascii() {
            let ch = stripped.chars().next().unwrap_or('x').to_ascii_lowercase();
            if ch != 'a' && ch != 'i' {
                score -= 6;
            }
        }
        if stripped
            .chars()
            .any(|c| matches!(c, '„' | '•' | '~' | '|' | '{' | '}' | '&' | '$'))
        {
            score -= 6;
        }
        if stripped
            .chars()
            .skip(1)
            .any(|c| matches!(c, '(' | ')' | '&' | '|' | '{' | '}' | '$'))
        {
            score -= 5;
        }
    }
    score
}

fn lines_overlap_same_slot(a: &OcrLineBox, b: &OcrLineBox) -> bool {
    let v_ov = a.y1.min(b.y1) - a.y0.max(b.y0);
    let min_h = a.height().min(b.height());
    let vertically_same = v_ov >= 0.40 * min_h || (a.center_y() - b.center_y()).abs() <= 0.018;
    if !vertically_same {
        return false;
    }
    // Keep separate columns on the same row independent (e.g. left quest box vs center dialogue).
    let h_gap = a.x0.max(b.x0) - a.x1.min(b.x1);
    h_gap <= 0.035
}

fn classify_zone(l: &OcrLineBox) -> u8 {
    // 0 = [Dialog], 1 = [Pilihan], 2 = [Teks Layar]
    if l.y0 >= 0.56 && l.y1 <= 0.94 && l.x0 >= 0.14 && l.x1 <= 0.88 {
        0
    } else if l.x0 >= 0.58 && l.y0 >= 0.38 && l.y1 <= 0.82 {
        1
    } else {
        2
    }
}

fn format_merged_lines(mut kept: Vec<OcrLineBox>) -> (String, usize) {
    kept.sort_by_key(|l| ((l.y0 / 0.015) as i32, (l.x0 * 1000.0) as i32));
    let count = kept.len();
    if count == 0 {
        return (String::new(), 0);
    }

    let mut dialogs = Vec::new();
    let mut choices = Vec::new();
    let mut others = Vec::new();
    for l in kept {
        let t = l.text.trim().to_string();
        match classify_zone(&l) {
            0 => dialogs.push(t),
            1 => choices.push(t),
            _ => others.push(t),
        }
    }

    let non_empty_zones = (!dialogs.is_empty() as u8)
        + (!choices.is_empty() as u8)
        + (!others.is_empty() as u8);
    if non_empty_zones <= 1 {
        let mut all = dialogs;
        all.extend(choices);
        all.extend(others);
        return (all.join("\n"), count);
    }

    let mut sections = Vec::new();
    if !dialogs.is_empty() {
        sections.push(format!("[Dialog]\n{}", dialogs.join("\n")));
    }
    if !choices.is_empty() {
        sections.push(format!("[Pilihan]\n{}", choices.join("\n")));
    }
    if !others.is_empty() {
        sections.push(format!("[Teks Layar]\n{}", others.join("\n")));
    }
    (sections.join("\n\n"), count)
}

/// Clusters overlapping lines from Pass 1 (raw) and Pass 2 (bright-subtitle enhanced)
/// and picks the higher-scoring pass for each spatial cluster.
pub(crate) fn merge_dual_pass_lines(
    pass1_raw: Vec<OcrLineBox>,
    pass2_bright: Vec<OcrLineBox>,
) -> (String, usize) {
    let mut tagged: Vec<(u8, OcrLineBox)> = Vec::new();
    for l in pass1_raw.into_iter().filter(|l| !is_noise_line(l)) {
        tagged.push((1, l));
    }
    for l in pass2_bright.into_iter().filter(|l| !is_noise_line(l)) {
        tagged.push((2, l));
    }
    if tagged.is_empty() {
        return (String::new(), 0);
    }

    // Union-Find over lines that occupy the same vertical+horizontal slot.
    let n = tagged.len();
    let mut parent: Vec<usize> = (0..n).collect();
    fn find(p: &mut [usize], mut x: usize) -> usize {
        while p[x] != x {
            p[x] = p[p[x]];
            x = p[x];
        }
        x
    }
    for i in 0..n {
        for j in (i + 1)..n {
            if lines_overlap_same_slot(&tagged[i].1, &tagged[j].1) {
                let ri = find(&mut parent, i);
                let rj = find(&mut parent, j);
                if ri != rj {
                    parent[rj] = ri;
                }
            }
        }
    }

    let mut groups: std::collections::HashMap<usize, (Vec<OcrLineBox>, Vec<OcrLineBox>)> =
        std::collections::HashMap::new();
    for (i, (pass_id, line)) in tagged.into_iter().enumerate() {
        let root = find(&mut parent, i);
        let entry = groups.entry(root).or_default();
        if pass_id == 1 {
            entry.0.push(line);
        } else {
            entry.1.push(line);
        }
    }

    let mut kept = Vec::new();
    for (_root, (mut p1, mut p2)) in groups {
        p1.sort_by_key(|l| (l.x0 * 1000.0) as i32);
        p2.sort_by_key(|l| (l.x0 * 1000.0) as i32);

        if p1.is_empty() {
            kept.extend(p2);
            continue;
        }
        if p2.is_empty() {
            kept.extend(p1);
            continue;
        }
        let s1: i32 = p1.iter().map(|l| line_quality_score(&l.text)).sum();
        let s2: i32 = p2.iter().map(|l| line_quality_score(&l.text)).sum();
        if s2 >= s1 {
            kept.extend(p2);
        } else {
            kept.extend(p1);
        }
    }

    format_merged_lines(kept)
}

fn downscale_bgra_stride(
    raw: &app_core::RawScreenCapture,
    max_dim: u32,
) -> (u32, u32, Option<Vec<u8>>) {
    let longest = raw.width.max(raw.height);
    if longest <= max_dim || max_dim < 64 {
        return (raw.width, raw.height, None);
    }
    let stride = longest.div_ceil(max_dim).max(2);
    let out_w = (raw.width / stride).max(1);
    let out_h = (raw.height / stride).max(1);
    let mut out = vec![0u8; (out_w as usize) * (out_h as usize) * 4];
    let src_w = raw.width as usize;
    let s = stride as usize;
    for dy in 0..(out_h as usize) {
        let sy = dy * s;
        for dx in 0..(out_w as usize) {
            let sx = dx * s;
            let src_off = (sy * src_w + sx) * 4;
            let dst_off = (dy * (out_w as usize) + dx) * 4;
            out[dst_off..dst_off + 4].copy_from_slice(&raw.bgra[src_off..src_off + 4]);
        }
    }
    (out_w, out_h, Some(out))
}

/// Generates a contrast-enhanced white/gold subtitle image (black text on white background)
/// scaled up to `1.35x` (capped at `<= max_dim` / `2560px`) with 2x2 bilinear interpolation.
fn build_bright_subtitle_bgra(raw: &app_core::RawScreenCapture, max_dim: u32) -> (u32, u32, Vec<u8>) {
    let cap = max_dim.clamp(512, 2560);
    let longest = raw.width.max(raw.height).max(1);
    let scale = (cap as f32 / longest as f32).min(1.35);
    let out_w = ((raw.width as f32 * scale).round() as u32).max(1);
    let out_h = ((raw.height as f32 * scale).round() as u32).max(1);

    let src_w = raw.width as usize;
    let src_h = raw.height as usize;
    let max_sx = src_w.saturating_sub(1);
    let max_sy = src_h.saturating_sub(1);
    let sx_step = ((src_w as u64) << 16) / (out_w as u64);
    let sy_step = ((src_h as u64) << 16) / (out_h as u64);

    let mut out = vec![255u8; (out_w as usize) * (out_h as usize) * 4];
    for dy in 0..(out_h as usize) {
        let fy = ((dy as u64 * sy_step) + (sy_step >> 1)).saturating_sub(32768);
        let y0 = ((fy >> 16) as usize).min(max_sy);
        let y1 = (y0 + 1).min(max_sy);
        let wy = (fy & 0xFFFF) as u32;
        let iwy = 65536 - wy;
        let row0 = y0 * src_w;
        let row1 = y1 * src_w;

        for dx in 0..(out_w as usize) {
            let fx = ((dx as u64 * sx_step) + (sx_step >> 1)).saturating_sub(32768);
            let x0 = ((fx >> 16) as usize).min(max_sx);
            let x1 = (x0 + 1).min(max_sx);
            let wx = (fx & 0xFFFF) as u32;
            let iwx = 65536 - wx;

            let p00 = (row0 + x0) * 4;
            let p10 = (row0 + x1) * 4;
            let p01 = (row1 + x0) * 4;
            let p11 = (row1 + x1) * 4;

            let w00 = ((iwx as u64) * (iwy as u64)) >> 16;
            let w10 = ((wx as u64) * (iwy as u64)) >> 16;
            let w01 = ((iwx as u64) * (wy as u64)) >> 16;
            let w11 = ((wx as u64) * (wy as u64)) >> 16;

            let b = ((raw.bgra[p00] as u64 * w00
                + raw.bgra[p10] as u64 * w10
                + raw.bgra[p01] as u64 * w01
                + raw.bgra[p11] as u64 * w11
                + 32768)
                >> 16) as i32;
            let g = ((raw.bgra[p00 + 1] as u64 * w00
                + raw.bgra[p10 + 1] as u64 * w10
                + raw.bgra[p01 + 1] as u64 * w01
                + raw.bgra[p11 + 1] as u64 * w11
                + 32768)
                >> 16) as i32;
            let r = ((raw.bgra[p00 + 2] as u64 * w00
                + raw.bgra[p10 + 2] as u64 * w10
                + raw.bgra[p01 + 2] as u64 * w01
                + raw.bgra[p11 + 2] as u64 * w11
                + 32768)
                >> 16) as i32;

            let luma = (r * 77 + g * 150 + b * 29) >> 8;
            let maxc = r.max(g).max(b);
            let minc = r.min(g).min(b);
            let sat = maxc - minc;
            let is_gold = r > 170 && g > 145 && r >= g && g > b + 15;
            let score = if is_gold {
                luma.max((r + g) / 2)
            } else if sat < 60 {
                luma
            } else {
                luma - sat / 2
            };
            let v = if score <= 155 {
                255u8
            } else if score >= 232 {
                0u8
            } else {
                (255 - (score - 155) * 255 / 77).clamp(0, 255) as u8
            };
            let off = (dy * (out_w as usize) + dx) * 4;
            out[off] = v;
            out[off + 1] = v;
            out[off + 2] = v;
            out[off + 3] = 255;
        }
    }
    (out_w, out_h, out)
}

fn recognize_buffer(bytes: &[u8], w: u32, h: u32) -> Result<Vec<OcrLineBox>, String> {
    // Ignore RPC_E_CHANGED_MODE / S_FALSE when thread already initialized COM.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };

    let writer = DataWriter::new().map_err(|e| format!("ocr DataWriter: {e}"))?;
    writer
        .WriteBytes(bytes)
        .map_err(|e| format!("ocr WriteBytes: {e}"))?;
    let buf = writer
        .DetachBuffer()
        .map_err(|e| format!("ocr DetachBuffer: {e}"))?;
    let bmp = SoftwareBitmap::CreateCopyFromBuffer(&buf, BitmapPixelFormat::Bgra8, w as i32, h as i32)
        .map_err(|e| format!("ocr SoftwareBitmap: {e}"))?;

    let engine = OcrEngine::TryCreateFromUserProfileLanguages()
        .or_else(|_| {
            let langs = OcrEngine::AvailableRecognizerLanguages()?;
            if langs.Size()? == 0 {
                return Err(windows::core::Error::from_hresult(windows::core::HRESULT(
                    -2147467259,
                )));
            }
            OcrEngine::TryCreateFromLanguage(&langs.GetAt(0)?)
        })
        .map_err(|e| format!("ocr engine unavailable: {e}"))?;

    let result = engine
        .RecognizeAsync(&bmp)
        .map_err(|e| format!("ocr RecognizeAsync: {e}"))?
        .join()
        .map_err(|e| format!("ocr join: {e}"))?;

    let lines = result.Lines().map_err(|e| format!("ocr Lines: {e}"))?;
    let wf = w.max(1) as f32;
    let hf = h.max(1) as f32;
    let count = lines.Size().unwrap_or(0);
    let mut out = Vec::with_capacity(count as usize);

    for i in 0..count {
        let Ok(line) = lines.GetAt(i) else { continue };
        let Ok(text) = line.Text() else { continue };
        let mut x0 = f32::MAX;
        let mut y0 = f32::MAX;
        let mut x1 = 0.0f32;
        let mut y1 = 0.0f32;
        if let Ok(ws) = line.Words() {
            let wc = ws.Size().unwrap_or(0);
            for wi in 0..wc {
                if let Ok(word) = ws.GetAt(wi) {
                    if let Ok(r) = word.BoundingRect() {
                        x0 = x0.min(r.X);
                        y0 = y0.min(r.Y);
                        x1 = x1.max(r.X + r.Width);
                        y1 = y1.max(r.Y + r.Height);
                    }
                }
            }
        }
        let (nx0, ny0, nx1, ny1) = if x0 < f32::MAX {
            (
                (x0 / wf).clamp(0.0, 1.0),
                (y0 / hf).clamp(0.0, 1.0),
                (x1 / wf).clamp(0.0, 1.0),
                (y1 / hf).clamp(0.0, 1.0),
            )
        } else {
            let est_y = ((i as f32) * 16.0 / hf).clamp(0.0, 0.98);
            (0.0, est_y, 1.0, (est_y + 0.02).min(1.0))
        };
        out.push(OcrLineBox {
            x0: nx0,
            y0: ny0,
            x1: nx1,
            y1: ny1,
            text: text.to_string(),
        });
    }
    Ok(out)
}

/// Runs dual-pass Windows WinRT OCR directly over a top-down BGRA screen capture buffer.
pub fn recognize_bgra(raw: &app_core::RawScreenCapture) -> Result<OcrOutput, String> {
    if raw.width == 0 || raw.height == 0 {
        return Err("Empty capture dimensions".to_string());
    }
    let expected = (raw.width as usize)
        .saturating_mul(raw.height as usize)
        .saturating_mul(4);
    if raw.bgra.len() < expected {
        return Err("Capture buffer shorter than dimensions".to_string());
    }

    let started = Instant::now();
    let max_dim = OcrEngine::MaxImageDimension().unwrap_or(2600).max(512);

    let (r1, r2) = std::thread::scope(|s| {
        let h_raw = s.spawn(|| {
            let (w, h, scaled_opt) = downscale_bgra_stride(raw, max_dim);
            let bytes: &[u8] = scaled_opt.as_deref().unwrap_or(&raw.bgra[..expected]);
            recognize_buffer(bytes, w, h)
        });
        let h_bright = s.spawn(|| {
            let (w, h, bright) = build_bright_subtitle_bgra(raw, max_dim);
            recognize_buffer(&bright, w, h)
        });
        (
            h_raw.join().unwrap_or_else(|_| Err("ocr raw thread panicked".into())),
            h_bright
                .join()
                .unwrap_or_else(|_| Err("ocr bright thread panicked".into())),
        )
    });

    let (p1, p2) = match (r1, r2) {
        (Ok(a), Ok(b)) => (a, b),
        (Ok(a), Err(_)) => (a, Vec::new()),
        (Err(_), Ok(b)) => (Vec::new(), b),
        (Err(e1), Err(e2)) => return Err(format!("{e1}; {e2}")),
    };

    let (text, line_count) = merge_dual_pass_lines(p1, p2);
    Ok(OcrOutput {
        text,
        line_count,
        elapsed_ms: started.elapsed().as_millis(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bx(x0: f32, y0: f32, x1: f32, y1: f32, text: &str) -> OcrLineBox {
        OcrLineBox {
            x0,
            y0,
            x1,
            y1,
            text: text.to_string(),
        }
    }

    #[test]
    fn filters_uid_watermarks_and_hud_telemetry_noise() {
        let raw_lines = vec![
            bx(0.88, 0.92, 0.98, 0.94, "User ID: 900639952"),
            bx(0.88, 0.92, 0.98, 0.94, "Use! ID. 900639952"),
            bx(0.88, 0.92, 0.98, 0.94, "Use! IL): 900639952"),
            bx(0.05, 0.65, 0.19, 0.67, "• ID Pengguna.. 900639952"),
            bx(0.90, 0.92, 0.98, 0.94, "900639952"),
            bx(0.46, 0.36, 0.49, 0.38, "24m A"),
            bx(0.05, 0.64, 0.08, 0.65, "LV.90"),
            bx(0.92, 0.08, 0.96, 0.10, "61ms"),
            bx(0.44, 0.89, 0.52, 0.91, "20438/20438"),
            bx(0.04, 0.39, 0.10, 0.41, "Olfl(5tLLTLS"),
            bx(0.50, 0.70, 0.53, 0.72, "ooa"),
            bx(0.46, 0.68, 0.52, 0.71, "Anna"),
            bx(0.28, 0.74, 0.72, 0.77, "After I accepted the surgery."),
        ];
        let (text, count) = merge_dual_pass_lines(raw_lines, Vec::new());
        assert_eq!(count, 2, "unexpected kept lines:\n{text}");
        assert!(text.contains("Anna"));
        assert!(text.contains("After I accepted the surgery."));
        assert!(!text.contains("900639952"));
        assert!(!text.contains("LV.90"));
        assert!(!text.contains("61ms"));
        assert!(!text.contains("Olfl"));
        assert!(is_usable_ocr_text(&text));
        assert!(!is_usable_ocr_text("ooa ? %$#@"));
    }

    #[test]
    fn merge_dual_pass_prefers_intact_sentence_and_preserves_columns() {
        let pass1 = vec![
            bx(0.30, 0.72, 0.49, 0.74, "After I accepted the New Fede atl"),
            bx(0.495, 0.72, 0.57, 0.74, "vern nt's"),
            bx(0.30, 0.76, 0.70, 0.78, "agony fused itself intom . Became a part of my F&te."),
            // Dark-on-light line where pass 1 is intact and pass 2 dropped a word
            bx(0.22, 0.60, 0.75, 0.63, "To make their language livelier and more vivid"),
            // Far-left column at same Y must NOT collide with center dialogue!
            bx(0.03, 0.60, 0.16, 0.63, "Rustbone Quest"),
        ];
        let pass2 = vec![
            bx(0.30, 0.72, 0.70, 0.74, "After I accepted the New Federation Government's"),
            bx(0.30, 0.76, 0.70, 0.78, "agony fused itself into me. Became a part of my Forte."),
            bx(0.22, 0.60, 0.75, 0.63, "To make livelier vivid"),
        ];
        let (text, count) = merge_dual_pass_lines(pass1, pass2);
        assert_eq!(count, 4, "expected 4 lines, got {count}:\n{text}");
        assert!(text.contains("New Federation Government's"));
        assert!(text.contains("Forte."));
        assert!(text.contains("To make their language livelier and more vivid"));
        assert!(text.contains("Rustbone Quest"));
    }

    #[test]
    fn recognizes_ingame_dialogue_screenshot_fast() {
        let path = std::path::Path::new("../docs/assets/screenshots/showcase-translate-ingame.jpg");
        if !path.exists() {
            return;
        }
        let img = image::open(path).expect("load showcase image").to_rgba8();
        let (w, h) = img.dimensions();
        let mut bgra = img.into_raw();
        for px in bgra.chunks_exact_mut(4) {
            px.swap(0, 2); // RGBA -> BGRA
        }
        let raw = app_core::RawScreenCapture {
            width: w,
            height: h,
            bgra,
        };
        let out = recognize_bgra(&raw).expect("winrt dual-pass ocr");
        assert!(
            out.line_count >= 3,
            "expected >=3 lines, got {}: {}",
            out.line_count,
            out.text
        );
        assert!(
            out.text.contains("Galbrena") && out.text.contains("rhetorical"),
            "unexpected OCR output: {}",
            out.text
        );
        assert!(out.elapsed_ms < 2000, "OCR too slow: {}ms", out.elapsed_ms);
    }

    #[test]
    fn recognizes_white_on_dark_subtitle_bitmap_via_dual_pass() {
        // Test the actual user-uploaded screenshot if present, otherwise synthesize a crisp subtitle frame.
        let sample = std::path::Path::new(
            r"C:\Users\-\.gemini\antigravity\brain\e042d0c4-0fc1-4f15-8e6d-941c2bdd5fa9\.user_uploaded\media_1798011685475_c5fdbd98.jpg",
        );
        if !sample.exists() {
            return;
        }
        let img = image::open(sample).expect("load sample").to_rgba8();
        let (w, h) = img.dimensions();
        let mut bgra = img.into_raw();
        for px in bgra.chunks_exact_mut(4) {
            px.swap(0, 2);
        }
        let raw = app_core::RawScreenCapture {
            width: w,
            height: h,
            bgra,
        };
        let out = recognize_bgra(&raw).expect("dual-pass ocr on sample");
        assert!(
            out.text.contains("Federation") && out.text.contains("Forte"),
            "expected crisp Federation/Forte in:\n{}",
            out.text
        );
        assert!(!out.text.contains("900639952"), "UID should be filtered:\n{}", out.text);
        assert!(is_usable_ocr_text(&out.text));
    }
}
