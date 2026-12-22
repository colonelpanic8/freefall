//! System fallback fonts for egui, whose bundled fonts cover only Latin, Greek, Cyrillic and emoji.
use cosmic_text::{
    Fallback, FontSystem, PlatformFallback, fontdb,
    skrifa::{FontRef, MetadataProvider},
};
use eframe::egui::{self, FontData, FontDefinitions, FontFamily};
use unicode_script::Script;

/// One representative character per script that the bundled fonts lack. Han comes first so the
/// locale's CJK face wins the shared ideographs.
const PROBES: &[(Script, char)] = &[
    (Script::Han, '中'),
    (Script::Hangul, '한'),
    (Script::Hiragana, 'あ'),
    (Script::Katakana, 'ア'),
    (Script::Bopomofo, 'ㄅ'),
    (Script::Thai, 'ก'),
    (Script::Lao, 'ກ'),
    (Script::Khmer, 'ក'),
    (Script::Myanmar, 'က'),
    (Script::Tibetan, 'ཀ'),
    (Script::Devanagari, 'क'),
    (Script::Bengali, 'ক'),
    (Script::Gurmukhi, 'ਕ'),
    (Script::Gujarati, 'ક'),
    (Script::Oriya, 'କ'),
    (Script::Tamil, 'க'),
    (Script::Telugu, 'క'),
    (Script::Kannada, 'ಕ'),
    (Script::Malayalam, 'ക'),
    (Script::Sinhala, 'ක'),
    (Script::Hebrew, 'א'),
    (Script::Arabic, 'ع'),
    (Script::Syriac, 'ܐ'),
    (Script::Thaana, 'ހ'),
    (Script::Armenian, 'Ա'),
    (Script::Georgian, 'ა'),
    (Script::Ethiopic, 'አ'),
    (Script::Cherokee, 'Ꭰ'),
    (Script::Mongolian, 'ᠠ'),
];

/// Faces that claim every codepoint but draw placeholder glyphs.
const PLACEHOLDER_FAMILIES: &[&str] = &["LastResort", "Last Resort"];

/// Loads fallback faces in the background and installs them once found.
pub(crate) fn install(ctx: &egui::Context) {
    ctx.set_fonts(definitions(Vec::new()));
    let ctx = ctx.clone();
    let spawned = std::thread::Builder::new()
        .name("freefall-fonts".into())
        .spawn(move || {
            let fallbacks = crate::ink::with_font_system(system_fallbacks);
            if fallbacks.is_empty() {
                return;
            }
            ctx.set_fonts(definitions(fallbacks));
            ctx.request_repaint();
        });
    if let Err(e) = spawned {
        eprintln!("[BAR] Could not load fallback fonts: {e}");
    }
}

fn definitions(fallbacks: Vec<(String, FontData)>) -> FontDefinitions {
    let mut fonts = FontDefinitions::default();
    let inter = FontData::from_static(include_bytes!("brand/inter/InterVariable.ttf"));
    fonts.font_data.insert("Inter".into(), inter.into());
    fonts
        .families
        .entry(FontFamily::Proportional)
        .or_default()
        .insert(0, "Inter".into());
    for (name, data) in fallbacks {
        for family in [FontFamily::Proportional, FontFamily::Monospace] {
            fonts.families.entry(family).or_default().push(name.clone());
        }
        fonts.font_data.insert(name, data.into());
    }
    fonts
}

fn system_fallbacks(font_system: &mut FontSystem) -> Vec<(String, FontData)> {
    let locale = han_locale(font_system.locale()).to_owned();
    let bundled: Vec<FontData> = FontDefinitions::default()
        .font_data
        .into_values()
        .map(|data| (*data).clone())
        .collect();
    let platform: &'static PlatformFallback = &PlatformFallback;
    select(
        font_system.db_mut(),
        &bundled,
        PROBES,
        |script| platform.script_fallback(script, &locale),
        platform.forbidden_fallback(),
    )
}

/// cosmic-text matches bare `ja`/`ko` and exact `zh-TW`/`zh-HK` tags.
fn han_locale(locale: &str) -> &str {
    match locale.split(['-', '_']).next() {
        Some(lang @ ("ja" | "ko")) => lang,
        _ => locale,
    }
}

/// Picks one face per uncovered probe, preferring the platform's families for that script and
/// otherwise scanning every system face.
fn select(
    db: &mut fontdb::Database,
    bundled: &[FontData],
    probes: &[(Script, char)],
    families: impl Fn(Script) -> &'static [&'static str],
    forbidden: &[&str],
) -> Vec<(String, FontData)> {
    let mut picked = Vec::new();
    let mut missing = Vec::new();
    for &(script, ch) in probes {
        if is_covered(bundled, &picked, ch) {
            continue;
        }
        let found = families(script).iter().find_map(|&name| {
            let id = db.query(&fontdb::Query {
                families: &[fontdb::Family::Name(name)],
                ..Default::default()
            })?;
            face_covers(db, id, ch).then_some(id)
        });
        match found {
            Some(id) => pick(db, &mut picked, id),
            None => missing.push(ch),
        }
    }
    missing.retain(|&ch| !is_covered(bundled, &picked, ch));
    if missing.is_empty() {
        return picked;
    }

    let mut best: Vec<Option<(u32, fontdb::ID)>> = vec![None; missing.len()];
    for face in db.faces() {
        if face.families.iter().any(|(family, _)| {
            forbidden.contains(&family.as_str()) || PLACEHOLDER_FAMILIES.contains(&family.as_str())
        }) {
            continue;
        }
        let rank = u32::from(face.style != fontdb::Style::Normal) * 1000
            + u32::from(face.monospaced) * 100
            + u32::from(face.weight.0.abs_diff(400));
        db.with_face_data(face.id, |data, index| {
            let Ok(font) = FontRef::from_index(data, index) else {
                return;
            };
            let charmap = font.charmap();
            for (slot, &ch) in best.iter_mut().zip(&missing) {
                if slot.is_none_or(|(r, _)| rank < r) && charmap.map(ch).is_some() {
                    *slot = Some((rank, face.id));
                }
            }
        });
    }
    for (slot, &ch) in best.iter().zip(&missing) {
        if let Some((_, id)) = *slot
            && !is_covered(bundled, &picked, ch)
        {
            pick(db, &mut picked, id);
        }
    }
    picked
}

fn pick(db: &mut fontdb::Database, picked: &mut Vec<(String, FontData)>, id: fontdb::ID) {
    let Some(face) = db.face(id) else {
        return;
    };
    let name = format!("system:{}:{}", face.post_script_name, face.index);
    if picked.iter().any(|(n, _)| *n == name) {
        return;
    }
    // SAFETY: as in cosmic-text, a system font file is mapped and assumed not to be rewritten in place.
    let Some((blob, index)) = (unsafe { db.make_shared_face_data(id) }) else {
        return;
    };
    picked.push((name, regular_weight(FontData::from_blob(blob, index))));
}

/// Variable faces otherwise render their default instance, which is Thin for Noto Sans CJK.
fn regular_weight(mut data: FontData) -> FontData {
    let regular = 400.0;
    if data.variation_axes().iter().any(|axis| {
        axis.tag == egui::epaint::text::Tag::new(b"wght") && axis.range.contains(regular)
    }) {
        data.tweak.coords.push("wght", regular);
    }
    data
}

fn is_covered(bundled: &[FontData], picked: &[(String, FontData)], ch: char) -> bool {
    bundled
        .iter()
        .chain(picked.iter().map(|(_, data)| data))
        .any(|data| covers(data.bytes(), data.index, ch))
}

fn face_covers(db: &fontdb::Database, id: fontdb::ID, ch: char) -> bool {
    db.with_face_data(id, |data, index| covers(data, index, ch))
        .unwrap_or(false)
}

fn covers(data: &[u8], index: u32, ch: char) -> bool {
    FontRef::from_index(data, index).is_ok_and(|font| font.charmap().map(ch).is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bundled(name: &str) -> FontData {
        (*FontDefinitions::default().font_data[name]).clone()
    }

    fn database(names: &[&str]) -> fontdb::Database {
        let mut db = fontdb::Database::new();
        for name in names {
            db.load_font_data(bundled(name).bytes().to_vec());
        }
        db
    }

    #[test]
    fn scans_for_uncovered_scripts_and_loads_each_face_once() {
        let mut db = database(&["Hack", "Ubuntu-Light"]);
        let probes = [
            (Script::Latin, 'A'),
            (Script::Latin, '\u{180}'),
            (Script::Latin, '\u{181}'),
        ];
        let picked = select(&mut db, &[bundled("Hack")], &probes, |_| &[], &[]);
        assert_eq!(picked.len(), 1);
        assert!(picked[0].0.contains("Ubuntu"));
    }

    #[test]
    fn prefers_platform_family_and_skips_covered_scripts() {
        let mut db = database(&["Hack", "Ubuntu-Light"]);
        let probes = [(Script::Latin, 'A')];
        let picked = select(&mut db, &[], &probes, |_| &["Hack"], &[]);
        assert_eq!(picked.len(), 1);
        assert!(picked[0].0.contains("Hack"));

        let picked = select(
            &mut db,
            &[bundled("Ubuntu-Light")],
            &probes,
            |_| &["Hack"],
            &[],
        );
        assert!(picked.is_empty());
    }

    #[test]
    fn normalizes_locale_for_han_unification() {
        assert_eq!(han_locale("ja-JP"), "ja");
        assert_eq!(han_locale("ko_KR"), "ko");
        assert_eq!(han_locale("zh-TW"), "zh-TW");
        assert_eq!(han_locale("en-US"), "en-US");
    }
}
