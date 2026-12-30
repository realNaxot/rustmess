pub const QUICK_REACTIONS: &[&str] = &["❤️", "😂", "😮", "😢", "😠", "👍"];

pub const PICKER_REACTIONS: &[&str] = &[
    "❤️", "😂", "😮", "😢", "😠", "👍", "👎", "🔥", "🎉", "😍", "🙏", "💯", "😭", "🥰", "🤣", "😊",
    "😎", "🤔", "👀", "💀", "✨", "🙌", "👏", "💙",
];

const ASSETS: &[(&str, &str, &[u8])] = &[
    ("❤", "emojis/2764.svg", include_bytes!("../assets/emojis/2764.svg")),
    ("😂", "emojis/1f602.svg", include_bytes!("../assets/emojis/1f602.svg")),
    ("😮", "emojis/1f62e.svg", include_bytes!("../assets/emojis/1f62e.svg")),
    ("😢", "emojis/1f622.svg", include_bytes!("../assets/emojis/1f622.svg")),
    ("😠", "emojis/1f620.svg", include_bytes!("../assets/emojis/1f620.svg")),
    ("👍", "emojis/1f44d.svg", include_bytes!("../assets/emojis/1f44d.svg")),
    ("👎", "emojis/1f44e.svg", include_bytes!("../assets/emojis/1f44e.svg")),
    ("🔥", "emojis/1f525.svg", include_bytes!("../assets/emojis/1f525.svg")),
    ("🎉", "emojis/1f389.svg", include_bytes!("../assets/emojis/1f389.svg")),
    ("😍", "emojis/1f60d.svg", include_bytes!("../assets/emojis/1f60d.svg")),
    ("🙏", "emojis/1f64f.svg", include_bytes!("../assets/emojis/1f64f.svg")),
    ("💯", "emojis/1f4af.svg", include_bytes!("../assets/emojis/1f4af.svg")),
    ("😭", "emojis/1f62d.svg", include_bytes!("../assets/emojis/1f62d.svg")),
    ("🥰", "emojis/1f970.svg", include_bytes!("../assets/emojis/1f970.svg")),
    ("🤣", "emojis/1f923.svg", include_bytes!("../assets/emojis/1f923.svg")),
    ("😊", "emojis/1f60a.svg", include_bytes!("../assets/emojis/1f60a.svg")),
    ("😎", "emojis/1f60e.svg", include_bytes!("../assets/emojis/1f60e.svg")),
    ("🤔", "emojis/1f914.svg", include_bytes!("../assets/emojis/1f914.svg")),
    ("👀", "emojis/1f440.svg", include_bytes!("../assets/emojis/1f440.svg")),
    ("💀", "emojis/1f480.svg", include_bytes!("../assets/emojis/1f480.svg")),
    ("✨", "emojis/2728.svg", include_bytes!("../assets/emojis/2728.svg")),
    ("🙌", "emojis/1f64c.svg", include_bytes!("../assets/emojis/1f64c.svg")),
    ("👏", "emojis/1f44f.svg", include_bytes!("../assets/emojis/1f44f.svg")),
    ("💙", "emojis/1f499.svg", include_bytes!("../assets/emojis/1f499.svg")),
];

pub fn normalize(emoji: &str) -> String {
    emoji.chars().filter(|ch| *ch != '\u{fe0f}').collect()
}

pub fn asset_path(emoji: &str) -> Option<&'static str> {
    let key = normalize(emoji);
    ASSETS.iter().find(|(glyph, _, _)| *glyph == key).map(|(_, path, _)| *path)
}

pub fn load(path: &str) -> Option<&'static [u8]> {
    ASSETS.iter().find(|(_, entry, _)| *entry == path).map(|(_, _, bytes)| *bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_all_reaction_emojis_to_embedded_svgs() {
        assert_eq!(asset_path("❤"), Some("emojis/2764.svg"));
        assert_eq!(asset_path("❤️"), Some("emojis/2764.svg"));
        assert_eq!(asset_path("nonexistent"), None);
        for emoji in QUICK_REACTIONS.iter().chain(PICKER_REACTIONS) {
            let path = asset_path(emoji).unwrap_or_else(|| panic!("missing asset for {emoji}"));
            let bytes = load(path).unwrap_or_else(|| panic!("missing bytes for {path}"));
            let text = std::str::from_utf8(bytes).unwrap();
            assert!(text.contains("<svg"), "{path} is not an SVG");
        }
    }
}
