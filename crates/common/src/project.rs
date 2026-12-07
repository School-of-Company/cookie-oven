//! One project name across sources. `config/project-aliases.txt` (`다른 이름 = 프로젝트`) maps a
//! Notion top-page title, a repo-derived name or a Discord category to the shared name. Applied
//! when a channel's project is written, so export and Hub matching see one name.

use std::collections::HashMap;
use std::sync::OnceLock;

/// Relative to the working directory, which is the repo for every collector.
const PATH: &str = "config/project-aliases.txt";

fn parse(text: &str) -> HashMap<String, String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| l.rsplit_once('='))
        .map(|(alias, name)| (alias.trim().to_lowercase(), name.trim().to_owned()))
        .filter(|(a, n)| !a.is_empty() && !n.is_empty())
        .collect()
}

fn aliases() -> &'static HashMap<String, String> {
    static A: OnceLock<HashMap<String, String>> = OnceLock::new();
    // A missing file means no aliases.
    A.get_or_init(|| parse(&std::fs::read_to_string(PATH).unwrap_or_default()))
}

/// The shared project name for `name`, or `name` itself.
pub fn canonical(name: &str) -> String {
    resolve(aliases(), name)
}

fn resolve(map: &HashMap<String, String>, name: &str) -> String {
    map.get(&name.trim().to_lowercase())
        .cloned()
        .unwrap_or_else(|| name.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aliases_map_case_insensitively() {
        let m =
            parse("# c\n박람회 = expo\n시민화폐, 광산 = gwangsan\nBitgoeul=bitgouel\nbad\n = x\n");
        assert_eq!(m.len(), 3);
        assert_eq!(resolve(&m, " 박람회 "), "expo");
        assert_eq!(resolve(&m, "시민화폐, 광산"), "gwangsan");
        assert_eq!(resolve(&m, "BITGOEUL"), "bitgouel");
        assert_eq!(resolve(&m, "rush"), "rush");
    }

    #[test]
    fn repo_file_parses() {
        let text = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../",
            "config/project-aliases.txt"
        ))
        .unwrap();
        assert_eq!(resolve(&parse(&text), "광탈페"), "gwangju");
    }
}
