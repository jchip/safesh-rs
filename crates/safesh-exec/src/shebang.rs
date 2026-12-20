//! `#!` lines that start a shell, and shebangless text scripts that Unix falls back to `/bin/sh` on.

use std::collections::VecDeque;
use std::io::Read as _;
use std::path::Path;

/// How an executable agent script should be launched by `PolicyLauncher`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScriptKind {
    /// Reroute into `safesh shell`.
    Shell(ShellExec),
    /// Native binary or non-shell interpreter (python3, node, etc.): run natively.
    Native,
    /// Shebang uses `env` syntax safesh cannot faithfully emulate; block instead of running ungated.
    Unsupported(String),
}

/// Shell interpreter, options, and `env` adjustments parsed from a script header.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ShellExec {
    pub interp: String,
    pub opts: Vec<String>,
    pub clear_env: bool,
    pub unset_vars: Vec<String>,
    pub set_vars: Vec<(String, String)>,
    pub chdir: Option<String>,
}

/// Whether `program` names `bash`, `sh`, `dash` or `zsh`. A zsh script is expected to be bash
/// and runs in the bash engine. Windows: `bash.exe` is `bash`.
pub fn is_shell(program: &str) -> bool {
    matches!(
        safesh_policy::paths::command_name(program),
        "bash" | "sh" | "dash" | "zsh"
    )
}

/// Classifies an executable script at `path`. Returns `None` if `path` cannot be opened/read.
pub fn classify_script(path: &Path) -> Option<ScriptKind> {
    let mut head = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(512)
        .read_to_end(&mut head)
        .ok()?;
    Some(classify_head(&head, cfg!(unix)))
}

fn is_native_binary(head: &[u8]) -> bool {
    if head.starts_with(b"MZ") || head.starts_with(b"\x7fELF") {
        return true;
    }
    let Some(magic) = head.get(..4) else {
        return false;
    };
    matches!(
        magic,
        // Mach-O 32/64 and fat/universal headers (big and little endian).
        [0xfe, 0xed, 0xfa, 0xce]
            | [0xce, 0xfa, 0xed, 0xfe]
            | [0xfe, 0xed, 0xfa, 0xcf]
            | [0xcf, 0xfa, 0xed, 0xfe]
            | [0xca, 0xfe, 0xba, 0xbe]
            | [0xbe, 0xba, 0xfe, 0xca]
            | [0xca, 0xfe, 0xba, 0xbf]
            | [0xbf, 0xba, 0xfe, 0xca]
    )
}

fn fallback_sh(unix_fallback: bool) -> ScriptKind {
    if unix_fallback {
        ScriptKind::Shell(ShellExec {
            interp: "/bin/sh".to_string(),
            ..ShellExec::default()
        })
    } else {
        ScriptKind::Native
    }
}

fn has_env_split_meta(tok: &str) -> bool {
    tok.contains(['\'', '"', '\\', '$'])
}

fn take_env_val(tokens: &mut VecDeque<String>, split: bool) -> Result<String, ScriptKind> {
    let Some(tok) = tokens.pop_front() else {
        return Err(ScriptKind::Unsupported(
            "env option in shebang is missing its value".into(),
        ));
    };
    if split && (tok.starts_with('#') || has_env_split_meta(&tok)) {
        return Err(ScriptKind::Unsupported(
            "env -S shebang uses quoting, escapes, or variable expansion".into(),
        ));
    }
    Ok(tok)
}

fn classify_head(head: &[u8], unix_fallback: bool) -> ScriptKind {
    let Some(after) = head.strip_prefix(b"#!") else {
        return if is_native_binary(head) {
            ScriptKind::Native
        } else {
            fallback_sh(unix_fallback)
        };
    };
    let line = after.split(|&b| b == b'\n').next().unwrap_or(&[]);
    let Ok(line) = std::str::from_utf8(line) else {
        return ScriptKind::Unsupported("non-UTF-8 shebang".into());
    };
    let mut tokens: VecDeque<String> = line.split_whitespace().map(String::from).collect();
    if tokens.is_empty() {
        // An empty `#!` causes ENOEXEC on macOS, falling back to `/bin/sh`.
        return fallback_sh(unix_fallback);
    }

    let mut exec = ShellExec::default();
    let mut split = false;
    while tokens
        .front()
        .is_some_and(|w| safesh_policy::paths::command_name(w) == "env")
    {
        tokens.pop_front();
        while let Some(tok) = tokens.front() {
            if split && tok.starts_with('#') {
                tokens.clear();
                break;
            }
            if split && has_env_split_meta(tok) {
                return ScriptKind::Unsupported(
                    "env -S shebang uses quoting, escapes, or variable expansion".into(),
                );
            }
            let s = tok.as_str();
            if s == "--" {
                tokens.pop_front();
                break;
            }
            if s == "-" {
                tokens.pop_front();
                exec.clear_env = true;
                continue;
            }
            if s.starts_with("--") {
                let tok = tokens.pop_front().unwrap();
                let (flag, attached) = match tok[2..].split_once('=') {
                    Some((k, v)) => (k, Some(v.to_string())),
                    None => (&tok[2..], None),
                };
                match flag {
                    "ignore-environment" if attached.is_none() => exec.clear_env = true,
                    "null" | "debug" if attached.is_none() => {}
                    "unset" => {
                        let v = match attached {
                            Some(v) => v,
                            None => match take_env_val(&mut tokens, split) {
                                Ok(v) => v,
                                Err(k) => return k,
                            },
                        };
                        exec.unset_vars.push(v);
                    }
                    "chdir" => {
                        let v = match attached {
                            Some(v) => v,
                            None => match take_env_val(&mut tokens, split) {
                                Ok(v) => v,
                                Err(k) => return k,
                            },
                        };
                        exec.chdir = Some(v);
                    }
                    "split-string" => {
                        split = true;
                        if let Some(v) = attached
                            && !v.is_empty()
                        {
                            tokens.push_front(v);
                        }
                    }
                    "argv0" => {
                        if attached.is_none()
                            && let Err(k) = take_env_val(&mut tokens, split)
                        {
                            return k;
                        }
                    }
                    _ => {
                        return ScriptKind::Unsupported(format!(
                            "unsupported env option --{flag} in shebang"
                        ));
                    }
                }
                continue;
            }
            if s.starts_with('-') && s.len() > 1 {
                let tok = tokens.pop_front().unwrap();
                let body = &tok[1..];
                for (j, c) in body.char_indices() {
                    let rest = &body[j + c.len_utf8()..];
                    match c {
                        'i' => exec.clear_env = true,
                        '0' | 'v' => {}
                        'S' => {
                            split = true;
                            if !rest.is_empty() {
                                tokens.push_front(rest.to_string());
                            }
                            break;
                        }
                        'u' => {
                            let v = if rest.is_empty() {
                                match take_env_val(&mut tokens, split) {
                                    Ok(v) => v,
                                    Err(k) => return k,
                                }
                            } else {
                                rest.to_string()
                            };
                            exec.unset_vars.push(v);
                            break;
                        }
                        'C' => {
                            let v = if rest.is_empty() {
                                match take_env_val(&mut tokens, split) {
                                    Ok(v) => v,
                                    Err(k) => return k,
                                }
                            } else {
                                rest.to_string()
                            };
                            exec.chdir = Some(v);
                            break;
                        }
                        'P' | 'a' => {
                            if rest.is_empty()
                                && let Err(k) = take_env_val(&mut tokens, split)
                            {
                                return k;
                            }
                            break;
                        }
                        _ => {
                            return ScriptKind::Unsupported(format!(
                                "unsupported env option -{c} in shebang"
                            ));
                        }
                    }
                }
                continue;
            }
            break;
        }
        while let Some(tok) = tokens.front() {
            if split && tok.starts_with('#') {
                tokens.clear();
                break;
            }
            if split && has_env_split_meta(tok) {
                return ScriptKind::Unsupported(
                    "env -S shebang uses quoting, escapes, or variable expansion".into(),
                );
            }
            let Some((k, v)) = tok.split_once('=').filter(|(k, _)| !k.is_empty()) else {
                break;
            };
            let (k, v) = (k.to_string(), v.to_string());
            tokens.pop_front();
            exec.set_vars.push((k, v));
        }
    }

    if let Some(tok) = tokens.front() {
        if split && tok.starts_with('#') {
            tokens.clear();
        } else if split && has_env_split_meta(tok) {
            return ScriptKind::Unsupported(
                "env -S shebang uses quoting, escapes, or variable expansion".into(),
            );
        }
    }
    let Some(interp) = tokens.pop_front() else {
        return ScriptKind::Native;
    };
    if !is_shell(&interp) {
        return ScriptKind::Native;
    }
    let mut opts = Vec::new();
    for tok in tokens {
        if split && tok.starts_with('#') {
            break;
        }
        if split && has_env_split_meta(&tok) {
            return ScriptKind::Unsupported(
                "env -S shebang uses quoting, escapes, or variable expansion".into(),
            );
        }
        // A lone `-` only ends the options, which the script path that follows does anyway.
        if tok != "-" {
            opts.push(tok);
        }
    }
    exec.interp = interp;
    exec.opts = opts;
    ScriptKind::Shell(exec)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Option<(String, Vec<String>)> {
        match classify_head(s.as_bytes(), false) {
            ScriptKind::Shell(e) => Some((e.interp, e.opts)),
            _ => None,
        }
    }

    fn shell(interp: &str, opts: &[&str]) -> (String, Vec<String>) {
        (
            interp.into(),
            opts.iter().map(|o| (*o).to_string()).collect(),
        )
    }

    #[test]
    fn direct_shells() {
        assert_eq!(p("#!/bin/sh\necho"), Some(shell("/bin/sh", &[])));
        assert_eq!(p("#! /bin/bash -e\r\n"), Some(shell("/bin/bash", &["-e"])));
        assert_eq!(p("#!/bin/dash -"), Some(shell("/bin/dash", &[])));
        assert_eq!(p("#!/usr/bin/zsh\n"), Some(shell("/usr/bin/zsh", &[])));
    }

    #[test]
    fn through_env() {
        assert_eq!(p("#!/usr/bin/env bash\n"), Some(shell("bash", &[])));
        assert_eq!(p("#!/usr/bin/env zsh\n"), Some(shell("zsh", &[])));
        assert_eq!(
            p("#!/usr/bin/env -S bash -eu\n"),
            Some(shell("bash", &["-eu"]))
        );
    }

    #[test]
    fn through_env_flags_and_vars() {
        assert_eq!(
            classify_head(b"#!/usr/bin/env -S -i bash\n", true),
            ScriptKind::Shell(ShellExec {
                interp: "bash".into(),
                clear_env: true,
                ..ShellExec::default()
            })
        );
        assert_eq!(
            classify_head(b"#!/usr/bin/env -S FOO=1 bash\n", true),
            ScriptKind::Shell(ShellExec {
                interp: "bash".into(),
                set_vars: vec![("FOO".into(), "1".into())],
                ..ShellExec::default()
            })
        );
        assert_eq!(
            classify_head(b"#!/usr/bin/env -u PATH bash\n", true),
            ScriptKind::Shell(ShellExec {
                interp: "bash".into(),
                unset_vars: vec!["PATH".into()],
                ..ShellExec::default()
            })
        );
        assert_eq!(
            classify_head(b"#!/usr/bin/env -S -i -u HOME -C /tmp FOO=1 bash -eu\n", true),
            ScriptKind::Shell(ShellExec {
                interp: "bash".into(),
                opts: vec!["-eu".into()],
                clear_env: true,
                unset_vars: vec!["HOME".into()],
                set_vars: vec![("FOO".into(), "1".into())],
                chdir: Some("/tmp".into()),
            })
        );
    }

    #[test]
    fn env_split_metachars_block_but_non_shell_stays_native() {
        assert!(matches!(
            classify_head(b"#!/usr/bin/env -S 'bash'\n", true),
            ScriptKind::Unsupported(_)
        ));
        assert!(matches!(
            classify_head(b"#!/usr/bin/env -S ba\\sh\n", true),
            ScriptKind::Unsupported(_)
        ));
        assert!(matches!(
            classify_head(b"#!/usr/bin/env -S $SHELL\n", true),
            ScriptKind::Unsupported(_)
        ));
        assert_eq!(
            classify_head(b"#!/usr/bin/env -S python3 -c \"print(1)\"\n", true),
            ScriptKind::Native
        );
        assert_eq!(
            classify_head(b"#!/usr/bin/env -S uv run --script\n", true),
            ScriptKind::Native
        );
    }

    #[test]
    fn shebangless_and_native_binary_detection() {
        assert_eq!(
            classify_head(b"echo no shebang\n", true),
            ScriptKind::Shell(ShellExec {
                interp: "/bin/sh".into(),
                ..ShellExec::default()
            })
        );
        assert_eq!(
            classify_head(b"", true),
            ScriptKind::Shell(ShellExec {
                interp: "/bin/sh".into(),
                ..ShellExec::default()
            })
        );
        assert_eq!(
            classify_head(b"#!\necho hi\n", true),
            ScriptKind::Shell(ShellExec {
                interp: "/bin/sh".into(),
                ..ShellExec::default()
            })
        );
        assert_eq!(classify_head(b"\x7fELF\x02\x01", true), ScriptKind::Native);
        assert_eq!(
            classify_head(b"\xcf\xfa\xed\xfe\x07\x00", true),
            ScriptKind::Native
        );
        assert_eq!(
            classify_head(b"\xca\xfe\xba\xbe\x00\x00", true),
            ScriptKind::Native
        );
        assert_eq!(classify_head(b"MZ\x90\x00", true), ScriptKind::Native);
    }

    #[test]
    fn not_a_shell() {
        assert_eq!(p("#!/usr/bin/env python3\n"), None);
        assert_eq!(p("#!/usr/bin/fish\n"), None);
        assert_eq!(p("echo no shebang\n"), None);
        assert_eq!(p(""), None);
        assert_eq!(p("#!\n"), None);
    }
}
