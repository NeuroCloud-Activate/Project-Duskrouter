//! Regression guard for the 2026-12-27 PowerShell mojibake incident:
//! a UTF-8 file rewritten with Windows PowerShell 5.1 `Get-Content` /
//! `Set-Content` had its non-ASCII punctuation garbled and gained a BOM.
//! Fails if any server source/template/asset text file contains those
//! garbled sequences, or if any scanned file carries a UTF-8 BOM.

use std::path::{Path, PathBuf};

const BAD_SEQUENCES: &[&str] = &[
    "\u{2014}\u{201d}", // em dash + right quote (was em dash)
    "\u{2014}\u{00a6}", // em dash + broken bar (was ellipsis)
    "\u{2014}\u{201c}", // em dash + left quote (was en dash)
    "\u{00e2}\u{2020}\u{2019}", // mojibake for right arrow
    "\u{00e2}\u{2020}\u{2018}", // mojibake for up arrow
    "\u{00e2}\u{2020}\u{201c}", // mojibake for down arrow
    "\u{00e2}\u{2030}\u{00a5}", // mojibake for >=
    "\u{00e2}\u{2030}\u{00a4}", // mojibake for <=
    "\u{00e2}\u{2021}\u{2019}", // mojibake for implies
    "\u{00e2}\u{20ac}\u{201d}", // classic double-encoded em dash
    "\u{00e2}\u{20ac}\u{00a6}", // classic double-encoded ellipsis
];

fn text_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            text_files(&path, out);
        } else if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| {
                matches!(
                    e.to_ascii_lowercase().as_str(),
                    "rs" | "html"
                        | "js"
                        | "css"
                        | "svg"
                        | "json"
                        | "toml"
                        | "md"
                        | "txt"
                        | "cjs"
                        | "webmanifest"
                )
            })
        {
            out.push(path);
        }
    }
}

#[test]
fn no_mojibake_sequences_in_server_sources() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    for sub in ["src", "templates", "assets"] {
        text_files(&root.join(sub), &mut files);
    }
    assert!(!files.is_empty(), "no server source files found under {}", root.display());
    let mut offenders: Vec<String> = Vec::new();
    for file in &files {
        let Ok(bytes) = std::fs::read(file) else {
            continue;
        };
        let rel = file.strip_prefix(&root).unwrap_or(file).display().to_string();
        if bytes.starts_with(&[0xef, 0xbb, 0xbf]) {
            offenders.push(format!("{rel}: UTF-8 BOM"));
        }
        let Ok(text) = std::str::from_utf8(&bytes) else {
            continue;
        };
        for bad in BAD_SEQUENCES {
            if text.contains(bad) {
                offenders.push(format!("{rel}: mojibake {bad:?}"));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "mojibake/BOM regression ({}):\n{}",
        offenders.len(),
        offenders.join("\n")
    );
}
