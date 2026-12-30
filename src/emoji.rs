use std::{collections::HashMap, io::Read, sync::OnceLock};

use flate2::read::GzDecoder;

pub const QUICK_REACTIONS: &[&str] = &["❤️", "😂", "😮", "😢", "😠", "👍"];

const CATALOG_GZ: &[u8] = include_bytes!("../assets/emojis/catalog.tsv.gz");
const SVGS_GZ: &[u8] = include_bytes!("../assets/emojis/twemoji.bin.gz");

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Category {
    Smileys,
    People,
    Animals,
    Food,
    Travel,
    Activities,
    Objects,
    Symbols,
    Flags,
}

impl Category {
    pub const ALL: &'static [Category] = &[
        Self::Smileys,
        Self::People,
        Self::Animals,
        Self::Food,
        Self::Travel,
        Self::Activities,
        Self::Objects,
        Self::Symbols,
        Self::Flags,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Smileys => "Smileys",
            Self::People => "People",
            Self::Animals => "Animals",
            Self::Food => "Food",
            Self::Travel => "Travel",
            Self::Activities => "Activities",
            Self::Objects => "Objects",
            Self::Symbols => "Symbols",
            Self::Flags => "Flags",
        }
    }

    pub fn icon_emoji(self) -> &'static str {
        match self {
            Self::Smileys => "😀",
            Self::People => "👍",
            Self::Animals => "🐶",
            Self::Food => "🍕",
            Self::Travel => "✈️",
            Self::Activities => "⚽",
            Self::Objects => "💡",
            Self::Symbols => "❤️",
            Self::Flags => "🏁",
        }
    }

    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "smileys" => Some(Self::Smileys),
            "people" => Some(Self::People),
            "animals" => Some(Self::Animals),
            "food" => Some(Self::Food),
            "travel" => Some(Self::Travel),
            "activities" => Some(Self::Activities),
            "objects" => Some(Self::Objects),
            "symbols" => Some(Self::Symbols),
            "flags" => Some(Self::Flags),
            _ => None,
        }
    }
}

pub struct EmojiEntry {
    pub glyph: String,
    pub path: String,
    pub category: Category,
    pub keywords: String,
}

struct EmojiDb {
    entries: Vec<EmojiEntry>,
    svgs: HashMap<String, Vec<u8>>,
}

static DB: OnceLock<EmojiDb> = OnceLock::new();

fn db() -> &'static EmojiDb {
    DB.get_or_init(|| {
        let mut catalog_raw = String::new();
        GzDecoder::new(CATALOG_GZ).read_to_string(&mut catalog_raw).unwrap_or_default();

        let mut entries = Vec::new();
        for line in catalog_raw.lines() {
            let mut cols = line.splitn(4, '\t');
            let (Some(glyph), Some(codepoint), Some(cat), Some(keywords)) =
                (cols.next(), cols.next(), cols.next(), cols.next())
            else {
                continue;
            };
            let Some(category) = Category::parse(cat) else { continue };
            entries.push(EmojiEntry {
                glyph: glyph.to_owned(),
                path: format!("emojis/{codepoint}.svg"),
                category,
                keywords: keywords.to_owned(),
            });
        }

        let mut blob = Vec::new();
        GzDecoder::new(SVGS_GZ).read_to_end(&mut blob).unwrap_or_default();

        let mut svgs = HashMap::with_capacity(entries.len());
        let mut pos = 0;
        while pos + 2 <= blob.len() {
            let key_len = u16::from_le_bytes([blob[pos], blob[pos + 1]]) as usize;
            pos += 2;
            if pos + key_len + 4 > blob.len() {
                break;
            }
            let key = String::from_utf8_lossy(&blob[pos..pos + key_len]).into_owned();
            pos += key_len;
            let svg_len = u32::from_le_bytes([blob[pos], blob[pos + 1], blob[pos + 2], blob[pos + 3]])
                as usize;
            pos += 4;
            if pos + svg_len > blob.len() {
                break;
            }
            svgs.insert(format!("emojis/{key}.svg"), blob[pos..pos + svg_len].to_vec());
            pos += svg_len;
        }

        EmojiDb { entries, svgs }
    })
}

pub fn normalize(emoji: &str) -> String {
    emoji.chars().filter(|ch| *ch != '\u{fe0f}').collect()
}

fn codepoint_key(emoji: &str, strip_fe0f: bool) -> String {
    emoji
        .chars()
        .filter(|ch| !strip_fe0f || *ch != '\u{fe0f}')
        .map(|ch| format!("{:x}", u32::from(ch)))
        .collect::<Vec<_>>()
        .join("-")
}

pub fn asset_path(emoji: &str) -> Option<String> {
    let db = db();
    let exact = format!("emojis/{}.svg", codepoint_key(emoji, false));
    if db.svgs.contains_key(&exact) {
        return Some(exact);
    }
    let stripped = format!("emojis/{}.svg", codepoint_key(emoji, true));
    if db.svgs.contains_key(&stripped) {
        return Some(stripped);
    }
    None
}

pub fn load(path: &str) -> Option<&'static [u8]> {
    db().svgs.get(path).map(Vec::as_slice)
}

pub fn search(query: &str, category: Option<Category>) -> Vec<&'static EmojiEntry> {
    let q = query.trim().to_lowercase();
    let db = db();
    if q.is_empty() {
        return db
            .entries
            .iter()
            .filter(|entry| category.is_none_or(|c| entry.category == c))
            .collect();
    }
    let terms: Vec<&str> = q.split_whitespace().collect();
    db.entries
        .iter()
        .filter(|entry| {
            terms.iter().all(|term| entry.keywords.contains(term) || entry.glyph.contains(term))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_full_twemoji_catalog_with_valid_svgs() {
        let db = db();
        assert!(db.entries.len() > 1500, "expected >1500 emojis, got {}", db.entries.len());
        for entry in &db.entries {
            let bytes = load(&entry.path)
                .unwrap_or_else(|| panic!("missing SVG bytes for {} ({})", entry.glyph, entry.path));
            let text = std::str::from_utf8(bytes).unwrap();
            assert!(text.contains("<svg"), "{} is not an SVG", entry.path);
        }
    }

    #[test]
    fn resolves_quick_multi_codepoint_and_flag_emojis() {
        for emoji in QUICK_REACTIONS {
            assert!(asset_path(emoji).is_some(), "missing {emoji}");
        }
        assert_eq!(asset_path("❤"), Some("emojis/2764.svg".to_owned()));
        assert_eq!(asset_path("❤️"), Some("emojis/2764.svg".to_owned()));
        assert!(asset_path("🇵🇱").is_some());
        assert!(asset_path("🇺🇸").is_some());
        assert!(asset_path("👨‍💻").is_some());
        assert_eq!(asset_path("nonexistent"), None);
    }

    #[test]
    fn searches_and_filters_by_category() {
        assert!(search("fire", None).iter().any(|e| e.glyph == "🔥"));
        assert!(search("heart", None).iter().any(|e| normalize(&e.glyph) == "❤"));
        assert!(!search("", Some(Category::Flags)).is_empty());
        assert!(search("", Some(Category::Smileys)).len() > 50);
    }
}
