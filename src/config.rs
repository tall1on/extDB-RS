/* extDB-RS
 * Copyright (C) 2026 Luke Grandke
 * SPDX-License-Identifier: GPL-3.0-or-later
 * See LICENSE and NOTICE in the repository root. */
//! Minimal INI parser (Boost ptree semantics subset) + `extdb3-conf.ini`
//! discovery/randomization.
//!
//! Parser rules: `;`/`#` full-line comments only, first `=` splits,
//! keys/values trimmed, duplicate keys/sections first-occurrence-wins for
//! reads (Boost `get` semantics), section/key case preserved as written.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Default)]
pub struct IniFile {
    /// Ordered sections; each holds ordered (key, value) pairs.
    sections: Vec<(String, Vec<(String, String)>)>,
}

impl IniFile {
    pub fn empty() -> Self {
        IniFile {
            sections: Vec::new(),
        }
    }

    pub fn parse(text: &str) -> Result<IniFile, String> {
        let mut ini = IniFile::empty();
        let mut current: Option<usize> = None;
        for (lineno, raw) in text.lines().enumerate() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with(';') || line.starts_with('#') {
                continue;
            }
            if let Some(rest) = line.strip_prefix('[') {
                let name = rest.strip_suffix(']').ok_or_else(|| {
                    format!(
                        "INI parse error line {}: malformed section header",
                        lineno + 1
                    )
                })?;
                let name = name.trim().to_string();
                current = Some(ini.section_index_or_insert(name));
                continue;
            }
            let eq = line.find('=').ok_or_else(|| {
                format!("INI parse error line {}: expected key = value", lineno + 1)
            })?;
            let key = line[..eq].trim().to_string();
            let value = line[eq + 1..].trim().to_string();
            let idx = match current {
                Some(i) => i,
                None => ini.section_index_or_insert(String::new()),
            };
            ini.sections[idx].1.push((key, value));
        }
        Ok(ini)
    }

    fn section_index_or_insert(&mut self, name: String) -> usize {
        if let Some(i) = self.sections.iter().position(|(n, _)| *n == name) {
            return i;
        }
        self.sections.push((name, Vec::new()));
        self.sections.len() - 1
    }

    pub fn has_section(&self, section: &str) -> bool {
        self.sections.iter().any(|(n, _)| n == section)
    }

    /// Section names in file order (duplicates merged).
    pub fn section_names(&self) -> Vec<String> {
        self.sections.iter().map(|(n, _)| n.clone()).collect()
    }

    /// First occurrence wins (Boost `get` semantics).
    pub fn get(&self, section: &str, key: &str) -> Option<&str> {
        self.sections
            .iter()
            .find(|(n, _)| n == section)
            .and_then(|(_, kv)| kv.iter().find(|(k, _)| k == key))
            .map(|(_, v)| v.as_str())
    }

    pub fn get_string(&self, section: &str, key: &str, default: &str) -> String {
        self.get(section, key).unwrap_or(default).to_string()
    }

    /// Lenient integer read: missing/unparsable -> `None`.
    pub fn get_i64(&self, section: &str, key: &str) -> Option<i64> {
        self.get(section, key)
            .and_then(|v| v.trim().parse::<i64>().ok())
    }

    /// Lenient bool read: missing/unparsable -> default.
    pub fn get_bool(&self, section: &str, key: &str, default: bool) -> bool {
        match self.get(section, key) {
            Some(v) => parse_bool_lenient(v).unwrap_or(default),
            None => default,
        }
    }

    /// Strict bool read with default; present-but-unparsable is an error.
    pub fn get_bool_strict(&self, section: &str, key: &str, default: bool) -> Result<bool, String> {
        match self.get(section, key) {
            None => Ok(default),
            Some(v) => parse_bool_lenient(v)
                .ok_or_else(|| format!("invalid bool for {section}.{key}: {v:?}")),
        }
    }

    /// Remove and return the first occurrence of `section.key`
    /// (supports the destructive consumption semantics of the original
    /// SQL_CUSTOM loader).
    pub fn take(&mut self, section: &str, key: &str) -> Option<String> {
        let sidx = self.sections.iter().position(|(n, _)| n == section)?;
        let kv = &mut self.sections[sidx].1;
        let kidx = kv.iter().position(|(k, _)| k == key)?;
        Some(kv.remove(kidx).1)
    }

    /// Keys still present in a section (after any `take`s).
    pub fn remaining_keys(&self, section: &str) -> Vec<String> {
        match self.sections.iter().find(|(n, _)| n == section) {
            Some((_, kv)) => kv.iter().map(|(k, _)| k.clone()).collect(),
            None => Vec::new(),
        }
    }
}

/// Bool values accepted by Boost ptree's bool conversion (subset):
/// `true`/`false`/`1`/`0`, case-insensitive.
pub fn parse_bool_lenient(v: &str) -> Option<bool> {
    let t = v.trim();
    if t.eq_ignore_ascii_case("true") || t == "1" {
        Some(true)
    } else if t.eq_ignore_ascii_case("false") || t == "0" {
        Some(false)
    } else {
        None
    }
}

pub fn load_file(path: &Path) -> Result<IniFile, String> {
    let bytes = fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let text = String::from_utf8_lossy(&bytes);
    IniFile::parse(&text)
}

/// Directory containing the extension library. An empty library path
/// (test application) means the current directory, mirroring the original
/// test app's relative-path config lookup.
pub fn library_dir(library_path: &Path) -> PathBuf {
    if library_path.as_os_str().is_empty() {
        return std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    }
    match library_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

#[derive(Debug, Clone)]
pub struct DiscoveredConfig {
    pub path: PathBuf,
    /// Directory used as `ext_info.path` (config file's parent).
    pub base_path: PathBuf,
    /// True when found by searching for a renamed ini (never renamed again).
    pub found_via_search: bool,
}

/// First (sorted) `extdb3-conf*.ini` in `dir`.
fn find_renamed(dir: &Path) -> Option<PathBuf> {
    fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.starts_with("extdb3-conf") && name.ends_with(".ini")
        })
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .min()
}

/// Config discovery: (1) `<lib_dir>/extdb3-conf.ini`; (2) a renamed
/// `extdb3-conf*.ini` next to the library — where [`randomize`] leaves it,
/// so this is what every start after the first one finds; (3) the same one
/// level up. Sorted pick, vs the original's arbitrary directory order.
pub fn discover(lib_dir: &Path) -> Option<DiscoveredConfig> {
    let direct = lib_dir.join("extdb3-conf.ini");
    if direct.is_file() {
        return Some(DiscoveredConfig {
            path: direct,
            base_path: lib_dir.to_path_buf(),
            found_via_search: false,
        });
    }
    let parent = lib_dir.parent().filter(|p| !p.as_os_str().is_empty());
    std::iter::once(lib_dir).chain(parent).find_map(|dir| {
        find_renamed(dir).map(|path| DiscoveredConfig {
            path,
            base_path: dir.to_path_buf(),
            found_via_search: true,
        })
    })
}

/// Rename `path` to `extdb3-conf-<8 chars A-Z0-9>.ini` in the same directory.
pub fn randomize(path: &Path) -> std::io::Result<PathBuf> {
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ1234567890";
    let mut state = {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9E3779B97F4A7C15);
        nanos ^ (std::process::id() as u64).wrapping_mul(0x2545F4914F6CDD1D)
    };
    if state == 0 {
        state = 0x2545F4914F6CDD1D;
    }
    let mut name = String::from("extdb3-conf-");
    for _ in 0..8 {
        // xorshift64*
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        let v = state.wrapping_mul(0x2545F4914F6CDD1D);
        name.push(CHARS[(v >> 32) as usize % CHARS.len()] as char);
    }
    name.push_str(".ini");
    let target = path.with_file_name(name);
    fs::rename(path, &target)?;
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trims_and_leading_space_password() {
        let ini = IniFile::parse("[Database]\nPassword =  changeme\nIP = 127.0.0.1\n").unwrap();
        assert_eq!(ini.get("Database", "Password"), Some("changeme"));
        assert_eq!(ini.get_string("Database", "IP", ""), "127.0.0.1");
    }

    #[test]
    fn comments_and_first_equals() {
        let ini = IniFile::parse("; comment\n# hash comment\n[Main]\nVersion = 1\nKey = a=b=c\n")
            .unwrap();
        assert_eq!(ini.get("Main", "Version"), Some("1"));
        assert_eq!(ini.get("Main", "Key"), Some("a=b=c"));
    }

    #[test]
    fn duplicate_first_wins() {
        let ini = IniFile::parse("[DB]\nPassword = first\nPassword = second\n").unwrap();
        assert_eq!(ini.get("DB", "Password"), Some("first"));
    }

    #[test]
    fn case_preserved() {
        let ini = IniFile::parse("[DaTa]\nPaSs = x\n").unwrap();
        assert_eq!(ini.get("DaTa", "PaSs"), Some("x"));
        assert_eq!(ini.get("data", "pass"), None);
    }

    #[test]
    fn malformed_lines_error() {
        assert!(IniFile::parse("[Main]\nno equals here\n").is_err());
        assert!(IniFile::parse("[Main\nVersion = 1\n").is_err());
    }

    #[test]
    fn take_consumes_first() {
        let mut ini = IniFile::parse("[S]\na = 1\nb = 2\na = 3\n").unwrap();
        assert_eq!(ini.take("S", "a").as_deref(), Some("1"));
        assert_eq!(ini.remaining_keys("S"), vec!["b", "a"]);
        assert_eq!(ini.get("S", "a"), Some("3"));
        assert_eq!(ini.take("S", "missing"), None);
    }

    #[test]
    fn bool_and_int_reads() {
        let ini =
            IniFile::parse("[Main]\nThreads = 4\nBad = xyz\nFlag = true\nPort = 3306\n").unwrap();
        assert_eq!(ini.get_i64("Main", "Threads"), Some(4));
        assert_eq!(ini.get_i64("Main", "Bad"), None);
        assert!(ini.get_bool("Main", "Flag", false));
        assert!(!ini.get_bool("Main", "Missing", false));
        assert!(ini.get_bool_strict("Main", "Bad", false).is_err());
        assert_eq!(parse_bool_lenient("1"), Some(true));
        assert_eq!(parse_bool_lenient("FALSE"), Some(false));
        assert_eq!(parse_bool_lenient("yes"), None);
    }

    fn temp_subdir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("extdb3rs-config-test-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn discovery_direct_and_parent() {
        let base = temp_subdir("disc");
        let lib = base.join("lib");
        fs::create_dir_all(&lib).unwrap();
        // Parent search finds randomized name.
        fs::write(
            base.join("extdb3-conf-ABCD1234.ini"),
            "[Main]\nVersion = 1\n",
        )
        .unwrap();
        let found = discover(&lib).expect("parent search");
        assert!(found.found_via_search);
        assert_eq!(found.base_path, base);
        // Direct wins.
        fs::write(lib.join("extdb3-conf.ini"), "[Main]\nVersion = 1\n").unwrap();
        let found = discover(&lib).expect("direct");
        assert!(!found.found_via_search);
        assert_eq!(found.base_path, lib);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn randomized_config_is_found_on_next_start() {
        let base = temp_subdir("randrestart");
        let lib = base.join("lib");
        fs::create_dir_all(&lib).unwrap();
        fs::write(lib.join("extdb3-conf.ini"), "[Main]\nVersion = 1\n").unwrap();
        // First start: found directly, then renamed in place.
        let first = discover(&lib).expect("first start");
        assert!(!first.found_via_search);
        let renamed = randomize(&first.path).unwrap();
        // Second start: found next to the library, same base directory.
        let second = discover(&lib).expect("second start");
        assert_eq!(second.path, renamed);
        assert_eq!(second.base_path, lib);
        assert!(second.found_via_search, "must not be renamed again");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn randomize_renames() {
        let base = temp_subdir("rand");
        let p = base.join("extdb3-conf.ini");
        fs::write(&p, "x").unwrap();
        let target = randomize(&p).unwrap();
        assert!(target.is_file());
        assert!(!p.exists());
        let name = target.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("extdb3-conf-") && name.ends_with(".ini"));
        assert_eq!(name.len(), "extdb3-conf-".len() + 8 + ".ini".len());
        let _ = fs::remove_dir_all(&base);
    }
}
