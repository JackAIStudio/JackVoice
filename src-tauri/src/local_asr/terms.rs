use crate::{history, hotwords, normalize};
use std::{collections::HashMap, path::Path};

// Only fixed names and the user's explicitly saved glossary can enter a prompt.
// Never send history sentences, application contents or a generated prompt to the cloud.
const TECH: &[&str] = &[
    "JackVoice",
    "Claude Code",
    "Codex",
    "GitHub",
    "DaVinci Resolve",
    "Final Cut Pro",
    "ChatGPT",
    "OpenAI",
    "Gemini",
    "Xcode",
    "API Key",
    "WebSocket",
    "MCP",
    "MLX",
    "ASR",
    "Whisper",
    "Rust",
    "Cursor",
    "Docker",
    "AI",
    "Python",
    "GPT",
    "Claude",
    "OpenClaw",
    "MacBook Pro",
    "Mac",
    "macOS",
    "Google",
    "Skill",
    "Skills",
    "Agent",
    "Agents",
    "Tauri",
    "Swift",
    "DaVinci",
    "A-roll",
    "B-roll",
    "YouTube",
    "Notion",
    "BGM",
    "API",
    "CLI",
    "App",
    "iPhone",
    "iOS",
    "Android",
    "ChatCut",
    "Chrome",
    "JSON",
    "Figma",
    "TTS",
    "PDF",
    "Git",
    "Gmail",
    "MP4",
    "Windows",
    "Grok",
    "Safari",
    "Apple Silicon",
    "SwiftUI",
];

pub struct Vocabulary {
    pub words: Vec<String>,
    rules: Vec<(String, String)>,
    punctuation: bool,
}
fn key(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric() || "+#.".contains(*c))
        .collect::<String>()
        .to_lowercase()
}
impl Vocabulary {
    pub fn new(
        dir: &Path,
        hot: &[String],
        replacements: &[(String, String)],
        punctuation: bool,
    ) -> Self {
        let recent = history::load(dir)
            .records
            .into_iter()
            .take(100)
            .map(|r| r.text.to_lowercase())
            .collect::<Vec<_>>();
        Self::build(hot, replacements, &recent, punctuation)
    }
    fn build(
        hot: &[String],
        replacements: &[(String, String)],
        recent: &[String],
        punctuation: bool,
    ) -> Self {
        let mut names = HashMap::new();
        for text in TECH
            .iter()
            .copied()
            .chain(hot.iter().map(String::as_str))
            .chain(
                replacements
                    .iter()
                    .map(|(_, t)| t.as_str())
                    .filter(|t| t.chars().any(|c| c.is_ascii_alphabetic())),
            )
        {
            if !(2..=32).contains(&text.chars().count())
                || !text
                    .chars()
                    .all(|c| c.is_alphanumeric() || " -.+#".contains(c))
            {
                continue;
            }
            let k = key(text);
            if k.is_empty() {
                continue;
            }
            if text.contains(' ') || !names.contains_key(&k) {
                names.insert(k, text.to_owned());
            }
        }
        let mut ranked = Vec::new();
        let mut rules = replacements.to_vec();
        for (k, w) in names {
            let l = w.to_lowercase();
            let score = recent
                .iter()
                .filter(|s| {
                    s.match_indices(&l).any(|(n, _)| {
                        !w.is_ascii()
                            || (!s
                                .as_bytes()
                                .get(n.wrapping_sub(1))
                                .is_some_and(u8::is_ascii_alphanumeric)
                                && !s
                                    .as_bytes()
                                    .get(n + l.len())
                                    .is_some_and(u8::is_ascii_alphanumeric))
                    })
                })
                .count();
            if score > 0 {
                ranked.push((score, w.clone()));
            }
            if w.is_ascii() && w.len() >= 3 && !w.contains(['+', '#', '.', '-']) {
                rules.push((w.clone(), w.clone()));
                if k != l {
                    rules.push((k, w.clone()));
                }
            }
        }
        ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let mut words = ranked
            .into_iter()
            .take(12)
            .map(|(_, w)| w)
            .collect::<Vec<_>>();
        // New personal names should get a chance even before their first correct transcript.
        for word in hot
            .iter()
            .rev()
            .filter(|s| {
                s.chars().count() <= 32
                    && s.chars()
                        .all(|c| c.is_alphanumeric() || " -.+#".contains(c))
            })
            .take(3)
        {
            if !words.iter().any(|w| key(w) == key(word)) {
                if words.len() == 12 {
                    words.pop();
                }
                words.insert(0, word.clone());
            }
        }
        for (from, to) in [
            ("Jack Voice", "JackVoice"),
            ("Web Socket", "WebSocket"),
            ("Chat GPT", "ChatGPT"),
            ("Git Hub", "GitHub"),
            ("Open AI", "OpenAI"),
        ] {
            rules.push((from.to_string(), to.to_string()));
        }
        Self {
            words,
            rules,
            punctuation,
        }
    }
    pub fn format(&self, text: &str) -> String {
        let mut s = normalize::normalize(text);
        if !self.punctuation {
            s.retain(|c| !"，。！？；、：".contains(c));
        }
        hotwords::apply_replacements(&s, &self.rules)
            .trim()
            .to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn prompts_are_ranked_and_bounded_and_personal_rules_win() {
        let v = Vocabulary::build(
            &["ClaudeCode".into()],
            &[("codex".into(), "CODEX".into())],
            &[
                "用 claude code 和 github".into(),
                "github 和 codex".into(),
                "private sentence".into(),
            ],
            true,
        );
        assert_eq!(v.words[0], "GitHub");
        assert!(v.words.contains(&"Claude Code".to_string()));
        assert!(!v.words.iter().any(|s| s.contains("private")));
        assert_eq!(
            v.format("用claudecode检查github和codex"),
            "用Claude Code检查GitHub和CODEX"
        );
    }
}
