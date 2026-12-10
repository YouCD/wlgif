//! CJK font fallback for egui (bundled fonts have no CJK glyphs).

use super::*;

/// Register an installed CJK font as a fallback so Chinese text renders.
///
/// egui's bundled fonts have no CJK glyphs, so without this, Chinese file
/// names and UI text show up as empty boxes. The font is loaded from disk
/// at startup (not embedded) to keep the binary small.
pub(crate) fn setup_fonts(cc: &eframe::CreationContext<'_>) {
    let Some(path) = find_cjk_font() else {
        return;
    };
    let Ok(bytes) = fs::read(&path) else {
        return;
    };

    let mut definitions = FontDefinitions::default();
    let id = "wlgif-cjk".to_owned();
    definitions
        .font_data
        .insert(id.clone(), std::sync::Arc::new(FontData::from_owned(bytes)));
    // Append as a fallback so Latin text keeps using the default fonts.
    if let Some(family) = definitions.families.get_mut(&FontFamily::Proportional) {
        family.push(id.clone());
    }
    if let Some(family) = definitions.families.get_mut(&FontFamily::Monospace) {
        family.push(id);
    }

    cc.egui_ctx.set_fonts(definitions);
}

/// Filename fragments that identify CJK fonts.

const CJK_HINTS: [&str; 12] = [
    "cjk",
    "wqy",
    "zenhei",
    "microhei",
    "sourcehan",
    "droidsansfallback",
    "notosanssc",
    "notosanscjk",
    "uming",
    "ukai",
    "arphic",
    "hanmono",
];

/// Search common font directories for an installed CJK font, preferring
/// the smallest file (e.g. wqy-microhei over a 100MB Noto CJK collection).
pub(crate) fn find_cjk_font() -> Option<PathBuf> {
    let home = std::env::var("HOME").unwrap_or_default();
    let roots = [
        Path::new("/usr/share/fonts"),
        Path::new("/usr/local/share/fonts"),
        &Path::new(&home).join(".fonts"),
        &Path::new(&home).join(".local/share/fonts"),
    ];

    let mut candidates = Vec::new();
    for root in roots {
        collect_cjk_fonts(&mut candidates, root, 0);
    }
    candidates.sort_by_key(|p| fs::metadata(p).map(|m| m.len()).unwrap_or(u64::MAX));
    candidates.into_iter().next()
}

fn collect_cjk_fonts(candidates: &mut Vec<PathBuf>, dir: &Path, depth: u8) {
    if depth > 4 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let entries: Vec<_> = entries.flatten().collect();

    for entry in &entries {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let lower = name.to_lowercase();
        let is_font = ["ttf", "ttc", "otf"].iter().any(|ext| lower.ends_with(ext));
        if is_font && CJK_HINTS.iter().any(|hint| lower.contains(hint)) {
            candidates.push(path);
        }
    }
    for entry in &entries {
        let path = entry.path();
        if path.is_dir() {
            collect_cjk_fonts(candidates, &path, depth + 1);
        }
    }
}
