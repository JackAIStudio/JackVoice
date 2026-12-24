pub use jackvoice_agent_bridge::hotwords::*;

use crate::storage;
use std::path::Path;

pub fn save(dir: &Path, words: &[String]) -> Result<(), String> {
    let raw = serde_json::to_vec_pretty(words).map_err(|e| e.to_string())?;
    storage::write_atomic(&hotwords_path(dir), &raw, true)
}

pub fn save_replacements(dir: &Path, rules: &[ReplacementRule]) -> Result<(), String> {
    let cleaned = sanitize_replacements(rules);
    let raw = serde_json::to_vec_pretty(&cleaned).map_err(|e| e.to_string())?;
    storage::write_atomic(&replacements_path(dir), &raw, true)
}

/// Keep original spelling in JackVoice. Only the Volc/TOS projection drops punctuation.
pub fn display_words(words: &[String]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    words
        .iter()
        .map(|s| s.trim())
        .filter(|s| {
            !s.chars().any(char::is_control)
                && s.chars().count() <= 80
                && is_valid_volc_hotword(s)
                && seen.insert(s.to_lowercase())
        })
        .take(MAX_HOTWORDS)
        .map(String::from)
        .collect()
}

/// A normalized phone glossary must not erase existing local spelling or merge C++ and C#.
pub fn save_synced(dir: &Path, words: &[String]) -> Result<(), String> {
    let mut known = std::collections::HashMap::<String, Vec<String>>::new();
    for w in load(dir)
        .into_iter()
        .filter(|w| normalize_volc_hotword(w) != *w)
    {
        known
            .entry(normalize_volc_hotword(&w).to_lowercase())
            .or_default()
            .push(w);
    }
    let restored = words
        .iter()
        .flat_map(|w| {
            known
                .remove(&normalize_volc_hotword(w).to_lowercase())
                .unwrap_or_else(|| vec![w.clone()])
        })
        .collect::<Vec<_>>();
    save(dir, &display_words(&restored))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn normalized_sync_preserves_local_spellings() {
        let path = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&path).unwrap();
        let terms = vec!["Claude Code".into(), "C++".into(), "C#".into()];
        save(&path, &display_words(&terms)).unwrap();
        let projected = recognition_words(&terms);
        assert_eq!(projected, vec!["ClaudeCode", "C"]);
        save_synced(&path, &projected).unwrap();
        assert_eq!(load(&path), terms);
        std::fs::remove_dir_all(path).unwrap();
    }
}
