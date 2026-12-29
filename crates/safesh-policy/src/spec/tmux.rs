//! tmux: its server starts the commands, outside safesh. So the engine takes over the command of a
//! new window, and text typed into a window is checked as a command line.

use super::{DESTRUCTIVE, Out, PLAIN, Parsed, Starter, Syn, Takeover, Text, TextKind, plain_words};

/// Every tmux command with its alias. tmux also takes a unique prefix of a name.
const COMMANDS: &[(&str, &str)] = &[
    ("attach-session", "attach"),
    ("bind-key", "bind"),
    ("break-pane", "breakp"),
    ("capture-pane", "capturep"),
    ("choose-buffer", ""),
    ("choose-client", ""),
    ("choose-tree", ""),
    ("clear-history", "clearhist"),
    ("clear-prompt-history", "clearphist"),
    ("clock-mode", ""),
    ("command-prompt", ""),
    ("confirm-before", "confirm"),
    ("copy-mode", ""),
    ("customize-mode", ""),
    ("delete-buffer", "deleteb"),
    ("detach-client", "detach"),
    ("display-menu", "menu"),
    ("display-message", "display"),
    ("display-panes", "displayp"),
    ("display-popup", "popup"),
    ("find-window", "findw"),
    ("has-session", "has"),
    ("if-shell", "if"),
    ("join-pane", "joinp"),
    ("kill-pane", "killp"),
    ("kill-server", ""),
    ("kill-session", ""),
    ("kill-window", "killw"),
    ("last-pane", "lastp"),
    ("last-window", "last"),
    ("link-window", "linkw"),
    ("list-buffers", "lsb"),
    ("list-clients", "lsc"),
    ("list-commands", "lscm"),
    ("list-keys", "lsk"),
    ("list-panes", "lsp"),
    ("list-sessions", "ls"),
    ("list-windows", "lsw"),
    ("load-buffer", "loadb"),
    ("lock-client", "lockc"),
    ("lock-server", "lock"),
    ("lock-session", "locks"),
    ("move-pane", "movep"),
    ("move-window", "movew"),
    ("new-pane", "newp"),
    ("new-session", "new"),
    ("new-window", "neww"),
    ("next-layout", "nextl"),
    ("next-window", "next"),
    ("paste-buffer", "pasteb"),
    ("pipe-pane", "pipep"),
    ("previous-layout", "prevl"),
    ("previous-window", "prev"),
    ("refresh-client", "refresh"),
    ("rename-session", "rename"),
    ("rename-window", "renamew"),
    ("resize-pane", "resizep"),
    ("resize-window", "resizew"),
    ("respawn-pane", "respawnp"),
    ("respawn-window", "respawnw"),
    ("rotate-window", "rotatew"),
    ("run-shell", "run"),
    ("save-buffer", "saveb"),
    ("select-layout", "selectl"),
    ("select-pane", "selectp"),
    ("select-window", "selectw"),
    ("send-keys", "send"),
    ("send-prefix", ""),
    ("server-access", ""),
    ("set-buffer", "setb"),
    ("set-environment", "setenv"),
    ("set-hook", ""),
    ("set-option", "set"),
    ("set-window-option", "setw"),
    ("show-buffer", "showb"),
    ("show-environment", "showenv"),
    ("show-hooks", ""),
    ("show-messages", "showmsgs"),
    ("show-options", "show"),
    ("show-prompt-history", "showphist"),
    ("show-window-options", "showw"),
    ("source-file", "source"),
    ("split-window", "splitw"),
    ("start-server", "start"),
    ("suspend-client", "suspendc"),
    ("swap-pane", "swapp"),
    ("swap-window", "swapw"),
    ("switch-client", "switchc"),
    ("switch-mode", ""),
    ("unbind-key", "unbind"),
    ("unlink-window", "unlinkw"),
    ("wait-for", "wait"),
];

const fn flags(name: &'static str, flags: &'static str, vals: &'static str) -> Starter {
    Starter {
        name,
        syn: Syn {
            short_val: vals,
            ..PLAIN
        },
        flags,
        longs: &[],
    }
}

const GLOBAL: Starter = flags("tmux", "2DhlNuvV", "fLST");

/// Commands that start a process in a window.
const WINDOW: &[Starter] = &[
    flags("new-session", "AdDEPX", "cefFnstxy"),
    flags("new-window", "abdEkPS", "ceFnt"),
    flags("new-pane", "AbCDfhIkKLMOPvWZ", "BceFlmpRsStTxXyY"),
    flags("split-window", "bdfhIkPvWZ", "BceFlmpRsStT"),
    flags("respawn-pane", "Ek", "cet"),
    flags("respawn-window", "Ek", "cet"),
    flags("display-popup", "BCEkN", "bcdehsStTwxy"),
];

/// Commands that give a string to a shell in the background. tmux expands formats in it first.
const BACKGROUND: &[Starter] = &[
    flags("run-shell", "bE", "cdt"),
    flags("pipe-pane", "IOo", "t"),
];

const SEND_KEYS: Starter = flags("send-keys", "FKlMRX", "cNt");
const SAVE_BUFFER: Starter = flags("save-buffer", "a", "b");
const LOAD_BUFFER: Starter = flags("load-buffer", "w", "bt");
const SET_OPTION: Starter = flags("set-option", "aFgopqsuUw", "t");

/// Options whose value is a command or changes how commands start.
const COMMAND_OPTIONS: &[&str] = &[
    "command-alias",
    "copy-command",
    "default-command",
    "default-shell",
    "editor",
    "lock-command",
];

fn resolve(name: &str) -> Option<&'static str> {
    if let Some((full, _)) = COMMANDS
        .iter()
        .find(|(full, alias)| *full == name || (!alias.is_empty() && *alias == name))
    {
        return Some(full);
    }
    let mut hits = COMMANDS.iter().filter(|(full, _)| full.starts_with(name));
    match (hits.next(), hits.next()) {
        (Some((full, _)), None) => Some(full),
        _ => None,
    }
}

/// One command of a tmux command line, which `;` splits.
struct Part {
    /// Index of the first word in `args`.
    at: usize,
    words: Vec<String>,
    /// The `;` is attached to the last word (`"echo a;"`).
    attached: bool,
}

fn split(args: &[String], from: usize) -> Vec<Part> {
    let mut parts = Vec::new();
    let mut words = Vec::new();
    let mut at = from;
    for (i, a) in args.iter().enumerate().skip(from) {
        let (word, ends) = if let Some(w) = a.strip_suffix("\\;") {
            (format!("{w};"), false)
        } else if let Some(w) = a.strip_suffix(';') {
            (w.to_string(), true)
        } else {
            (a.clone(), false)
        };
        let attached = ends && !word.is_empty();
        if attached || !ends {
            words.push(word);
        }
        if ends {
            parts.push(Part {
                at,
                words: std::mem::take(&mut words),
                attached,
            });
            at = i + 1;
        }
    }
    parts.push(Part {
        at,
        words,
        attached: false,
    });
    parts.retain(|p| !p.words.is_empty());
    parts
}

/// `None` when the global flags can't be read.
pub(super) fn tmux(args: &[String], out: &mut Out) -> Option<()> {
    let p = GLOBAL.parse(args)?;
    if p.vals(&["-f"]).iter().any(|f| *f != "/dev/null") {
        out.ask("tmux -f runs the commands in a file".to_string());
    }
    for part in split(args, args.len() - p.operands.len()) {
        let name = resolve(&part.words[0]);
        if name.and_then(|n| command(n, &part, out)).is_none() {
            out.ask(format!("tmux {}: cannot read its arguments", part.words[0]));
        }
    }
    Some(())
}

/// `#(cmd)` in a format runs `cmd`.
fn runs_in_format(s: &str) -> bool {
    s.contains("#(")
}

fn command(name: &'static str, part: &Part, out: &mut Out) -> Option<()> {
    let args = &part.words[1..];
    if let Some(st) = WINDOW.iter().find(|s| s.name == name) {
        let p = st.parse(args)?;
        if p.opts
            .iter()
            .any(|o| o.val.as_ref().is_some_and(|v| runs_in_format(v)))
        {
            return None;
        }
        let text = match &p.operands[..] {
            [] => return Some(()),
            [one] => one.clone(),
            words => words
                .iter()
                .map(|w| super::quote(w))
                .collect::<Vec<_>>()
                .join(" "),
        };
        if !is_plain_shell(&text) {
            let dir = p.last(if name == "display-popup" {
                &["-d"]
            } else {
                &["-c"]
            });
            take_line(text, dir, "", &p, part, out);
        }
        return Some(());
    }
    if let Some(st) = BACKGROUND.iter().find(|s| s.name == name) {
        let escape = if name == "pipe-pane" { "#%" } else { "#" };
        let p = st.parse(args)?;
        match &p.operands[..] {
            [] => {}
            // Formats, and dates in pipe-pane, are filled in later, so what runs isn't known yet.
            [one] if !one.contains(|c| escape.contains(c)) => {
                take_line(one.clone(), p.last(&["-c"]), escape, &p, part, out);
            }
            _ => return None,
        }
        return Some(());
    }
    if name == "send-keys" {
        return send_keys(args, out);
    }
    if args.iter().any(|a| runs_in_format(a)) {
        return None;
    }
    match name {
        "source-file" | "set-hook" | "bind-key" | "command-prompt" | "confirm-before"
        | "display-menu" | "if-shell" => {
            out.ask(format!("tmux {name} runs commands safesh can't check"));
        }
        "choose-buffer" | "choose-client" | "choose-tree" => {
            let p = flags(name, "GhikNrswZ", "FfKOt").parse(args)?;
            if !p.operands.is_empty() {
                return None;
            }
        }
        "save-buffer" => {
            for f in &SAVE_BUFFER.parse(args)?.operands {
                out.write(f.clone());
            }
        }
        "load-buffer" => {
            for f in LOAD_BUFFER
                .parse(args)?
                .operands
                .iter()
                .filter(|f| *f != "-")
            {
                out.read(f.clone());
            }
        }
        "set-option" | "set-window-option" => {
            let p = SET_OPTION.parse(args)?;
            let opt = p
                .operands
                .first()
                .map_or("", |o| o.split('[').next().unwrap_or_default());
            // tmux takes a unique prefix of an option too.
            if !opt.is_empty() && COMMAND_OPTIONS.iter().any(|c| c.starts_with(opt)) {
                out.ask(format!("tmux {opt} changes the commands tmux runs"));
            }
        }
        _ => {}
    }
    Some(())
}

/// A shell with nothing to run (`bash`, `zsh -l`): the same as a window with no command.
fn is_plain_shell(text: &str) -> bool {
    let Some(words) = plain_words(text, "") else {
        return text.trim().is_empty();
    };
    super::is_shell(super::base(&words[0]))
        && words[1..]
            .iter()
            .all(|w| matches!(w.as_str(), "-i" | "-l" | "-il" | "-li" | "--login"))
}

fn take_line(
    text: String,
    dir: Option<&str>,
    escape: &'static str,
    p: &Parsed,
    part: &Part,
    out: &mut Out,
) {
    // In `argv`, `tmux` itself is index 0.
    let end = 1 + part.at + part.words.len();
    out.destructive |= names_destructive(&text);
    out.takeovers.push(Takeover::Line {
        from: end - p.operands.len(),
        to: end,
        text: text.clone(),
        detached: true,
        then_next: part.attached,
        escape,
    });
    out.texts.push(Text {
        text,
        kind: TextKind::Line,
        dir: dir.map(str::to_string),
    });
}

fn send_keys(args: &[String], out: &mut Out) -> Option<()> {
    let p = SEND_KEYS.parse(args)?;
    if p.has("-X") {
        // Copy mode commands. The `pipe` ones take a shell command.
        return (!p.operands.iter().any(|a| a.contains("pipe"))).then_some(());
    }
    if p.has("-F") && p.operands.iter().any(|a| a.contains('#')) {
        return None;
    }
    let mut text = String::new();
    for key in &p.operands {
        match key.as_str() {
            _ if p.has("-l") => text.push_str(key),
            "Enter" | "KPEnter" | "C-m" | "C-j" | "^M" | "^J" => text.push('\n'),
            "Space" => text.push(' '),
            // Clears the line typed so far.
            "C-u" | "C-c" | "^U" | "^C" => {
                text.truncate(text.rfind('\n').map_or(0, |i| i + 1));
            }
            k if is_key(k) => {}
            k => text.push_str(k),
        }
    }
    if !text.trim().is_empty() {
        out.destructive |= names_destructive(&text);
        out.texts.push(Text {
            text,
            kind: TextKind::Typed,
            dir: None,
        });
    }
    Some(())
}

/// Whether a word of `text` names a program that destroys data. For text that is no shell code.
#[must_use]
pub fn names_destructive(text: &str) -> bool {
    text.split(|c: char| c.is_whitespace() || "\"'`;&|(){}$/".contains(c))
        .any(|w| DESTRUCTIVE.contains(&w))
}

fn is_key(k: &str) -> bool {
    const NAMED: &[&str] = &[
        "Escape", "Tab", "BTab", "BSpace", "DC", "Delete", "IC", "Insert", "Home", "End", "Up",
        "Down", "Left", "Right", "PageUp", "PPage", "PgUp", "PageDown", "NPage", "PgDn",
    ];
    let mut rest = k;
    let mut modified = false;
    while let Some(r) = ["C-", "M-", "S-"].iter().find_map(|m| rest.strip_prefix(m)) {
        rest = r;
        modified = true;
    }
    NAMED.contains(&rest)
        || rest
            .strip_prefix('F')
            .is_some_and(|n| n.parse::<u8>().is_ok_and(|n| (1..=12).contains(&n)))
        || (modified && rest.chars().count() == 1)
        || (rest.len() == 2 && rest.starts_with('^'))
}
