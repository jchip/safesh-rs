//! Command-spec table and wrapper rules (the Interpret stage).
//!
//! Turns one argv into typed items: the program to run, the paths it reads or writes, and
//! reasons to always ask. Command knowledge lives only here, as data.

mod tmux;

use crate::effect::Access;

pub use tmux::names_destructive;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    /// A program to run, as written (`git`, `./tool`, `/usr/bin/env`).
    Run(String),
    /// A starter (`nice`, `env`, `lockf`...) whose command has its own items. It needs no grant,
    /// unless the program is another one that only has the name.
    Starter(String),
    /// An interpreter given a script operand (`node app.js`). The policy judges the script when it
    /// is an existing file, else `program` as a plain [`Item::Run`].
    RunScript { program: String, script: String },
    /// A path argument, relative to the exec cwd unless absolute.
    Path { path: String, access: Access },
    /// A path to delete, or to move away. `filtered` means only some files below it go, as in `find . -name x -delete`.
    Delete { path: String, filtered: bool },
    /// Must ask whatever the lists say. Holds a short reason for the prompt.
    Ask(String),
}

/// A shell that another program would start, outside the engine. The engine puts itself in its
/// place, so the policy needs no grant for the shell. Indexes are into the argv.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Takeover {
    /// The word at `at` is a shell (`nice bash x.sh`).
    Shell { at: usize },
    /// The word at `at` is a path. When it is a shell script, its `#!` names the shell.
    Script { at: usize },
    /// The words in `from..to` are the shell command line `text`.
    Line {
        from: usize,
        to: usize,
        text: String,
        /// It outlives this run, in a tmux window.
        detached: bool,
        /// A tmux `;` was attached to the last word, so another tmux command may follow.
        then_next: bool,
        /// Characters that tmux expands in the line first. Doubled, they stand for themselves.
        escape: &'static str,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextKind {
    /// A command line some shell will run. The engine takes it over, see [`Takeover::Line`].
    Line,
    /// Keys typed into whatever runs in a tmux window. The engine can't take that over.
    Typed,
}

/// Shell text inside an argv.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Text {
    pub text: String,
    pub kind: TextKind,
    /// The dir it starts in, when the argv says so.
    pub dir: Option<String>,
}

/// Interpret one argv (`argv[0]` is the program as written) into run, path and ask items.
#[must_use]
pub fn interpret(argv: &[String]) -> Vec<Item> {
    run(argv, Nest::Top).items
}

/// Interpret once for policy, preserving wrapped arguments for rules on inner commands.
#[must_use]
pub(crate) fn interpret_for_policy(argv: &[String]) -> (Vec<Item>, Vec<WrappedCommand>) {
    let out = run(argv, Nest::Top);
    (out.items, out.commands)
}

pub(crate) struct WrappedCommand {
    pub argv: Vec<String>,
    /// Input supplies more words, or replaces this argv from the first uncertain word onward.
    pub unknown_tail: bool,
}

/// The shells in this argv that the engine must take over before it starts the program.
#[must_use]
pub fn takeovers(argv: &[String]) -> Vec<Takeover> {
    run(argv, Nest::Top).takeovers
}

/// Shell text in this argv, to check like a script.
#[must_use]
pub fn texts(argv: &[String]) -> Vec<Text> {
    run(argv, Nest::Top).texts
}

/// Whether `name` is a shell the engine stands in for.
#[must_use]
pub fn is_shell(name: &str) -> bool {
    matches!(name, "bash" | "sh" | "dash" | "zsh")
}

/// One word quoted for a shell.
#[must_use]
pub fn quote(word: &str) -> String {
    format!("'{}'", word.replace('\'', r"'\''"))
}

/// Who starts a command.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Nest {
    /// The engine.
    Top,
    /// Another program, from an argv the engine can change.
    Takeable,
    /// Another program, out of reach. A shell there gets a run check like any program.
    Out,
}

/// The takeover needs `/usr/bin/env`.
const TAKEABLE: Nest = if cfg!(unix) {
    Nest::Takeable
} else {
    Nest::Out
};

/// Programs that destroy data by what they do, whatever their arguments. `mv`, `find -delete`
/// and `git clean` depend on the arguments, so their parsers mark those.
const DESTRUCTIVE: &[&str] = &[
    "rm", "rmdir", "unlink", "shred", "srm", "truncate", "dd", "wipefs", "fdisk", "parted",
    "diskutil",
];

/// Whether this argv deletes, moves away or wipes data, also through a wrapper such as `xargs`.
/// A person must answer its prompts: auto drive leaves them alone.
#[must_use]
pub fn is_destructive(argv: &[String]) -> bool {
    run(argv, Nest::Top).destructive
}

#[derive(Default)]
struct Out {
    items: Vec<Item>,
    commands: Vec<WrappedCommand>,
    /// A known writer was seen somewhere in the chain.
    writer: bool,
    /// See [`is_destructive`].
    destructive: bool,
    takeovers: Vec<Takeover>,
    texts: Vec<Text>,
}

impl Out {
    /// Retain only the prefix whose values the wrapper's input cannot change.
    fn input_args(&mut self, replacement: impl Fn(&str) -> bool, append: bool) {
        for command in &mut self.commands {
            if let Some(at) = command.argv.iter().position(|a| replacement(a)) {
                command.argv.truncate(at);
                command.unknown_tail = true;
            }
            command.unknown_tail |= append;
        }
    }

    fn write(&mut self, path: impl Into<String>) {
        self.items.push(Item::Path {
            path: path.into(),
            access: Access::Write,
        });
        self.writer = true;
    }

    fn write_all(&mut self, paths: &[String]) {
        for p in paths {
            self.write(p.clone());
        }
    }

    fn delete(&mut self, path: impl Into<String>, filtered: bool) {
        self.items.push(Item::Delete {
            path: path.into(),
            filtered,
        });
        self.writer = true;
        self.destructive = true;
    }

    /// Whole paths that go away.
    fn delete_all(&mut self, paths: &[String]) {
        for p in paths {
            self.delete(p.clone(), false);
        }
    }

    fn read(&mut self, path: impl Into<String>) {
        self.items.push(Item::Path {
            path: path.into(),
            access: Access::Read,
        });
    }

    fn ask(&mut self, reason: String) {
        self.items.push(Item::Ask(reason));
    }

    fn unreadable(&mut self, cmd: &str) {
        self.writer = true;
        self.ask(format!("{cmd}: cannot read its arguments"));
    }

    /// Adds a command that this one starts and the engine can't reach.
    fn inner(&mut self, argv: &[String]) {
        self.merge(run(argv, Nest::Out), 0);
    }

    /// Adds the command that the last words of `args` make. `args` starts at index 1 of the argv.
    fn inner_tail(&mut self, args: &[String], tail: &[String]) {
        self.merge(run(tail, TAKEABLE), 1 + args.len() - tail.len());
    }

    /// Adds `inner`, whose argv starts at index `at` of this one.
    fn merge(&mut self, inner: Out, at: usize) {
        self.items.extend(inner.items);
        self.commands.extend(inner.commands);
        self.writer |= inner.writer;
        self.destructive |= inner.destructive;
        self.take(inner.takeovers, at);
        self.texts.extend(inner.texts);
    }

    fn take(&mut self, takeovers: Vec<Takeover>, by: usize) {
        self.takeovers
            .extend(takeovers.into_iter().map(|t| match t {
                Takeover::Shell { at } => Takeover::Shell { at: at + by },
                Takeover::Script { at } => Takeover::Script { at: at + by },
                Takeover::Line {
                    from,
                    to,
                    text,
                    detached,
                    then_next,
                    escape,
                } => Takeover::Line {
                    from: from + by,
                    to: to + by,
                    text,
                    detached,
                    then_next,
                    escape,
                },
            }));
    }

    /// The words `from..to` of the argv are a command line for a shell.
    fn line(&mut self, text: &str, from: usize, to: usize) {
        if TAKEABLE == Nest::Out {
            shell_string(text, self);
            return;
        }
        self.destructive |= names_destructive(text);
        self.takeovers.push(Takeover::Line {
            from,
            to,
            text: text.to_string(),
            detached: false,
            then_next: false,
            escape: "",
        });
        self.texts.push(Text {
            text: text.to_string(),
            kind: TextKind::Line,
            dir: None,
        });
    }
}

fn base(prog: &str) -> &str {
    crate::paths::command_name(prog)
}

fn join(dir: &str, path: &str) -> String {
    if crate::paths::is_absolute_str(path) {
        path.to_string()
    } else {
        format!("{}/{path}", dir.trim_end_matches('/'))
    }
}

// ---------------------------------------------------------------- option parser

/// Option syntax of one command.
#[derive(Default)]
struct Syn {
    /// Short flags that take a value: the rest of the cluster, else the next arg.
    short_val: &'static str,
    /// Short flags whose attached rest is the value and never take the next arg (`-i.bak`).
    short_end: &'static str,
    /// Long flags that take a value, as `--name=v` or `--name v`. Unique prefixes match.
    long_val: &'static [&'static str],
    /// Options end at the first operand (wrappers).
    stop: bool,
    /// Args like `-x` or `-w,a+x` are chmod modes, so they are operands.
    modeish: bool,
}

struct Opt {
    /// `-x` or `--name`.
    name: String,
    val: Option<String>,
}

#[derive(Default)]
struct Parsed {
    opts: Vec<Opt>,
    operands: Vec<String>,
}

impl Parsed {
    fn has(&self, name: &str) -> bool {
        self.opts.iter().any(|o| o.name == name)
    }

    /// Long flag given in full or as an abbreviation (three or more characters).
    fn has_long(&self, full: &str) -> bool {
        self.opts.iter().any(|o| {
            o.name.len() >= 5 && o.name.starts_with("--") && full.starts_with(&o.name[2..])
        })
    }

    fn vals(&self, names: &[&str]) -> Vec<&str> {
        self.opts
            .iter()
            .filter(|o| names.contains(&o.name.as_str()))
            .filter_map(|o| o.val.as_deref())
            .collect()
    }

    fn last(&self, names: &[&str]) -> Option<&str> {
        self.vals(names).last().copied()
    }
}

fn canon_long(name: &str, longs: &[&str]) -> String {
    if longs.contains(&name) || name.is_empty() {
        return name.to_string();
    }
    let hits: Vec<_> = longs.iter().filter(|l| l.starts_with(name)).collect();
    if let [one] = hits.as_slice() {
        return (**one).to_string();
    }
    name.to_string()
}

fn is_mode(arg: &str) -> bool {
    arg.len() > 1
        && arg.starts_with('-')
        && arg[1..]
            .chars()
            .all(|c| "rwxXstugoa,=+-01234567".contains(c))
}

/// `None` when a flag lacks its value.
fn parse(args: &[String], syn: &Syn) -> Option<Parsed> {
    let mut p = Parsed::default();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        i += 1;
        if a == "--" {
            p.operands.extend(args[i..].iter().cloned());
            return Some(p);
        }
        if let Some(body) = a.strip_prefix("--") {
            let (raw, val) = match body.split_once('=') {
                Some((key, value)) => (key, Some(value.to_string())),
                None => (body, None),
            };
            let name = canon_long(raw, syn.long_val);
            let val = if val.is_none() && syn.long_val.contains(&name.as_str()) {
                let v = args.get(i)?.clone();
                i += 1;
                Some(v)
            } else {
                val
            };
            p.opts.push(Opt {
                name: format!("--{name}"),
                val,
            });
            continue;
        }
        if a.len() > 1 && a.starts_with('-') && !(syn.modeish && is_mode(a)) {
            let body = &a[1..];
            for (j, c) in body.char_indices() {
                let rest = &body[j + c.len_utf8()..];
                let name = format!("-{c}");
                if syn.short_val.contains(c) {
                    let v = if rest.is_empty() {
                        let v = args.get(i)?.clone();
                        i += 1;
                        v
                    } else {
                        rest.to_string()
                    };
                    p.opts.push(Opt { name, val: Some(v) });
                    break;
                } else if syn.short_end.contains(c) {
                    let val = (!rest.is_empty()).then(|| rest.to_string());
                    p.opts.push(Opt { name, val });
                    break;
                }
                p.opts.push(Opt { name, val: None });
            }
            continue;
        }
        if syn.stop {
            p.operands.extend(args[i - 1..].iter().cloned());
            return Some(p);
        }
        p.operands.push(a.clone());
    }
    Some(p)
}

// ---------------------------------------------------------------- dispatch

fn run(full: &[String], nest: Nest) -> Out {
    let mut out = Out::default();
    let Some(prog) = full.first() else {
        return out;
    };
    if nest != Nest::Top {
        out.commands.push(WrappedCommand {
            argv: full.to_vec(),
            unknown_tail: false,
        });
    }
    let name = base(prog);
    let args = &full[1..];
    out.destructive =
        DESTRUCTIVE.contains(&name) || name.starts_with("mkfs") || name.starts_with("newfs");
    if nest == Nest::Takeable {
        if is_shell(name) {
            out.takeovers.push(Takeover::Shell { at: 0 });
        } else if crate::paths::has_path_sep(prog) {
            out.takeovers.push(Takeover::Script { at: 0 });
        }
    }
    if nest == Nest::Out || !is_shell(name) {
        out.items.push(match interp_script(name, args) {
            Some(script) => Item::RunScript {
                program: prog.clone(),
                script,
            },
            None => Item::Run(prog.clone()),
        });
    }
    // Only the engine may start safesh: it sets the run's trusted env over the script's. A
    // wrapper passes the script's env through, so a fake `HOME` would pick the policy.
    if nest != Nest::Top && name.eq_ignore_ascii_case("safesh") {
        out.ask("safesh started by another program".to_string());
    }
    let ok = match name {
        // zsh runs in the bash engine too; its script is expected to be bash.
        "bash" | "sh" | "dash" | "zsh" => {
            shell(args, &mut out);
            Some(())
        }
        "rm" | "rmdir" | "touch" | "mkdir" | "truncate" | "shred" | "tee" => {
            all_operands(name, args, &mut out)
        }
        "mv" | "cp" | "install" | "ln" => to_dest(name, args, &mut out),
        "rsync" => rsync(args, &mut out),
        "chmod" | "chown" | "chgrp" => owner_mode(name, args, &mut out),
        "sed" => sed(args, &mut out),
        "perl" => perl(args, &mut out),
        "dd" => {
            out.writer = true;
            for a in args {
                if let Some(of) = a.strip_prefix("of=") {
                    out.write(of);
                }
            }
            Some(())
        }
        "tar" => tar(args, &mut out),
        "unzip" => unzip(args, &mut out),
        "curl" => curl(args, &mut out),
        "wget" => wget(args, &mut out),
        "find" => find(args, &mut out),
        "git" => {
            git(args, &mut out);
            Some(())
        }
        "xargs" => xargs(args, &mut out),
        "sudo" | "doas" => sudo(name, args, &mut out),
        "tmux" if TAKEABLE == Nest::Out => None,
        "tmux" => tmux::tmux(args, &mut out),
        _ => {
            if let Some(st) = STARTERS.iter().find(|s| s.name == name) {
                // Unreadable args ask, whatever the starter's own name may do.
                let started = starter(st, args, &mut out);
                if started != Some(false) {
                    out.items[0] = Item::Starter(prog.clone());
                }
                started.map(|_| ())
            } else {
                Some(())
            }
        }
    };
    if ok.is_none() {
        out.unreadable(name);
    }
    out
}

// ---------------------------------------------------------------- interpreters

/// Enough option syntax of a script interpreter to find its script operand.
struct Interp {
    /// Long options (no `--`) that take the next arg unless written `--name=value`.
    long_val: &'static [&'static [&'static str]],
    /// Short options that take the rest of the cluster, else the next arg.
    short_val: &'static str,
    /// Options that mean no script file runs: inline code, package scripts, a test runner.
    long_none: &'static [&'static str],
    short_none: &'static str,
}

const NODE_VAL: &[&str] = &[
    "allow-fs-read",
    "allow-fs-write",
    "build-snapshot-config",
    "conditions",
    "cpu-prof-dir",
    "cpu-prof-interval",
    "cpu-prof-name",
    "debug-port",
    "diagnostic-dir",
    "disable-proto",
    "disable-warning",
    "dns-result-order",
    "env-file",
    "env-file-if-exists",
    "experimental-config-file",
    "experimental-loader",
    "experimental-package-map",
    "experimental-sea-config",
    "experimental-test-isolation",
    "experimental-test-tag-filter",
    "heap-prof-dir",
    "heap-prof-interval",
    "heap-prof-name",
    "heapsnapshot-near-heap-limit",
    "heapsnapshot-signal",
    "icu-data-dir",
    "import",
    "input-type",
    "inspect-port",
    "inspect-publish-uid",
    "loader",
    "localstorage-file",
    "max-http-header-size",
    "max-old-space-size-percentage",
    "network-family-autoselection-attempt-timeout",
    "openssl-config",
    "redirect-warnings",
    "report-dir",
    "report-directory",
    "report-filename",
    "report-signal",
    "require",
    "secure-heap",
    "secure-heap-min",
    "snapshot-blob",
    "test-concurrency",
    "test-coverage-branches",
    "test-coverage-exclude",
    "test-coverage-functions",
    "test-coverage-include",
    "test-coverage-lines",
    "test-global-setup",
    "test-isolation",
    "test-name-pattern",
    "test-random-seed",
    "test-reporter",
    "test-reporter-destination",
    "test-rerun-failures",
    "test-shard",
    "test-skip-pattern",
    "test-timeout",
    "title",
    "tls-cipher-list",
    "tls-keylog",
    "trace-event-categories",
    "trace-event-file-pattern",
    "trace-require-module",
    "unhandled-rejections",
    "use-largepages",
    "v8-pool-size",
    "watch-kill-signal",
    "watch-path",
];

const NODE: Interp = Interp {
    long_val: &[NODE_VAL],
    short_val: "rC",
    long_none: &["eval", "print", "run", "test", "interactive"],
    short_none: "epi",
};

/// tsx takes node's options plus its own.
const TSX: Interp = Interp {
    long_val: &[NODE_VAL, &["tsconfig", "include", "exclude", "ignore"]],
    ..NODE
};

const DENO: Interp = Interp {
    long_val: &[&[
        "cert",
        "conditions",
        "config",
        "ext",
        "import-map",
        "location",
        "lock",
        "minimum-dependency-age",
        "preload",
        "require",
        "seed",
    ]],
    short_val: "c",
    long_none: &[],
    short_none: "",
};

const DENO_SUBCOMMANDS: &[&str] = &[
    "add",
    "approve-scripts",
    "audit",
    "bench",
    "bundle",
    "cache",
    "check",
    "clean",
    "compile",
    "completions",
    "coverage",
    "deploy",
    "doc",
    "eval",
    "fmt",
    "help",
    "i",
    "info",
    "init",
    "install",
    "jupyter",
    "lint",
    "lsp",
    "outdated",
    "publish",
    "remove",
    "repl",
    "serve",
    "task",
    "test",
    "types",
    "uninstall",
    "update",
    "upgrade",
    "vendor",
    "x",
];

const BUN: Interp = Interp {
    long_val: &[&[
        "conditions",
        "config",
        "console-depth",
        "cpu-prof-dir",
        "cpu-prof-interval",
        "cpu-prof-name",
        "cron-period",
        "cron-title",
        "define",
        "disable-warning",
        "dns-result-order",
        "drop",
        "elide-lines",
        "env-file",
        "extension-order",
        "feature",
        "fetch-preconnect",
        "heap-prof-dir",
        "heap-prof-interval",
        "heap-prof-name",
        "import",
        "install",
        "jsx-factory",
        "jsx-fragment",
        "jsx-import-source",
        "jsx-runtime",
        "loader",
        "main-fields",
        "max-http-header-size",
        "port",
        "preload",
        "redirect-warnings",
        "require",
        "shell",
        "title",
        "tsconfig-override",
        "unhandled-rejections",
        "user-agent",
        "watch-kill-signal",
    ]],
    short_val: "rcdl",
    // `--cwd` moves where the script is found; `--filter` runs package scripts.
    long_none: &["eval", "print", "cwd", "filter", "workspaces"],
    short_none: "epF",
};

const BUN_SUBCOMMANDS: &[&str] = &[
    "a",
    "add",
    "audit",
    "build",
    "c",
    "check",
    "completions",
    "create",
    "dedupe",
    "discord",
    "exec",
    "feedback",
    "fmt",
    "help",
    "i",
    "info",
    "init",
    "install",
    "link",
    "outdated",
    "patch",
    "patch-commit",
    "pm",
    "prune",
    "publish",
    "remove",
    "repl",
    "rm",
    "test",
    "unlink",
    "update",
    "upgrade",
    "why",
    "x",
];

/// The script `node`, `bun`, `deno` or `tsx` would run, as written. `None` for inline code, a
/// subcommand other than running a script, or an argv shape we can't read.
fn interp_script(name: &str, args: &[String]) -> Option<String> {
    let (syn, subcommands, run_word): (&Interp, &[&str], &str) = match name {
        "node" => (&NODE, &[], ""),
        "tsx" => (&TSX, &[], "watch"),
        "bun" => (&BUN, BUN_SUBCOMMANDS, "run"),
        "deno" => (&DENO, DENO_SUBCOMMANDS, "run"),
        _ => return None,
    };
    let (first, rest) = interp_operand(args, syn)?;
    if !run_word.is_empty() && first == run_word {
        return interp_operand(rest, syn).map(|(script, _)| script.to_string());
    }
    if subcommands.contains(&first) {
        return None;
    }
    Some(first.to_string())
}

/// The first operand after the options and the args after it. `None` when there is none or an
/// option says no script file runs.
fn interp_operand<'a>(args: &'a [String], syn: &Interp) -> Option<(&'a str, &'a [String])> {
    let mut i = 0;
    while let Some(a) = args.get(i) {
        i += 1;
        if a == "--" {
            return args.get(i).map(|s| (s.as_str(), &args[i + 1..]));
        }
        if a == "-" {
            return None;
        }
        if let Some(body) = a.strip_prefix("--") {
            let (name, has_val) = body
                .split_once('=')
                .map_or((body, false), |(n, _)| (n, true));
            if syn.long_none.contains(&name) {
                return None;
            }
            if !has_val && syn.long_val.iter().any(|l| l.contains(&name)) {
                i += 1;
            }
            continue;
        }
        if let Some(body) = a.strip_prefix('-') {
            for (j, c) in body.char_indices() {
                if syn.short_none.contains(c) {
                    return None;
                }
                if syn.short_val.contains(c) {
                    if j + c.len_utf8() == body.len() {
                        i += 1;
                    }
                    break;
                }
            }
            continue;
        }
        return Some((a.as_str(), &args[i..]));
    }
    None
}

// ---------------------------------------------------------------- shells

/// `bash script.sh` reads the script. `-c` payloads are checked by the nested safesh.
fn shell(args: &[String], out: &mut Out) {
    let (mut c, mut s) = (false, false);
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        i += 1;
        if a == "--" {
            break;
        }
        if !(a.starts_with('-') || a.starts_with('+')) || a.len() < 2 {
            i -= 1;
            break;
        }
        if matches!(a.as_str(), "--rcfile" | "--init-file") {
            i += 1;
            continue;
        }
        if a.starts_with("--") {
            continue;
        }
        for ch in a[1..].chars() {
            match ch {
                'c' => c = true,
                's' => s = true,
                'o' | 'O' => i += 1,
                _ => {}
            }
        }
    }
    if !c
        && !s
        && let Some(script) = args.get(i)
    {
        out.read(script.clone());
    }
}

// ---------------------------------------------------------------- simple writers

fn syn_all(name: &str) -> Syn {
    match name {
        // BSD/POSIX `rm` and `rmdir` stop option parsing at the first operand, so `-f` after
        // a path is a filename in cwd. Checking it conservatively still allows `rm foo -f` in
        // writable dirs while blocking outside cwd.
        "rm" | "rmdir" => Syn {
            stop: true,
            ..Syn::default()
        },
        "touch" => Syn {
            short_val: "drtA",
            long_val: &["date", "reference", "time"],
            ..Syn::default()
        },
        "mkdir" => Syn {
            short_val: "m",
            long_val: &["mode"],
            ..Syn::default()
        },
        "truncate" => Syn {
            short_val: "sr",
            long_val: &["size", "reference"],
            ..Syn::default()
        },
        "shred" => Syn {
            short_val: "ns",
            long_val: &["iterations", "size", "random-source"],
            ..Syn::default()
        },
        _ => Syn::default(),
    }
}

fn all_operands(name: &str, args: &[String], out: &mut Out) -> Option<()> {
    let p = parse(args, &syn_all(name))?;
    out.writer = true;
    for o in p.operands {
        if matches!(name, "rm" | "shred") {
            out.delete(o, false);
        } else {
            out.write(o);
        }
    }
    Some(())
}

fn to_dest(name: &str, args: &[String], out: &mut Out) -> Option<()> {
    let syn = Syn {
        short_val: if name == "install" { "tSmogBf" } else { "tS" },
        long_val: &[
            "target-directory",
            "suffix",
            "mode",
            "owner",
            "group",
            "strip-program",
        ],
        ..Syn::default()
    };
    let p = parse(args, &syn)?;
    let ops = &p.operands;
    out.writer = true;
    if name == "install" && (p.has("-d") || p.has_long("directory")) {
        if ops.is_empty() {
            return None;
        }
        out.write_all(ops);
    } else if let Some(t) = p.last(&["-t", "--target-directory"]) {
        out.write(t);
        if name == "mv" {
            out.delete_all(ops);
        }
    } else if name == "ln" {
        match ops.len() {
            0 => return None,
            1 => out.write("."),
            _ => out.write(ops[ops.len() - 1].clone()),
        }
    } else if ops.len() < 2 {
        return None;
    } else if name == "mv" {
        out.delete_all(&ops[..ops.len() - 1]);
        out.write(ops[ops.len() - 1].clone());
    } else {
        out.write(ops[ops.len() - 1].clone());
    }
    Some(())
}

fn is_remote(s: &str) -> bool {
    // `C:\x` is a local drive path on Windows, not host `C`.
    if cfg!(windows) && crate::winpath::is_absolute(s) {
        return false;
    }
    s.starts_with("rsync://") || s.find(':').is_some_and(|c| c > 0 && !s[..c].contains('/'))
}

fn rsync(args: &[String], out: &mut Out) -> Option<()> {
    let syn = Syn {
        short_val: "efBTM@",
        long_val: &[
            "rsh",
            "exclude",
            "include",
            "exclude-from",
            "include-from",
            "files-from",
            "filter",
            "port",
            "bwlimit",
            "timeout",
            "contimeout",
            "rsync-path",
            "backup-dir",
            "suffix",
            "temp-dir",
            "partial-dir",
            "log-file",
            "log-file-format",
            "compare-dest",
            "copy-dest",
            "link-dest",
            "chmod",
            "chown",
            "usermap",
            "groupmap",
            "max-size",
            "min-size",
            "block-size",
            "modify-window",
            "password-file",
            "out-format",
            "info",
            "debug",
            "remote-option",
            "protocol",
            "iconv",
            "address",
            "sockopts",
            "write-batch",
            "read-batch",
            "only-write-batch",
            "checksum-choice",
            "compress-choice",
            "compress-level",
            "skip-compress",
            "max-delete",
            "stop-after",
            "stop-at",
        ],
        ..Syn::default()
    };
    let p = parse(args, &syn)?;
    out.writer = true;
    if p.operands.len() >= 2 {
        let dest = &p.operands[p.operands.len() - 1];
        if !is_remote(dest) {
            out.write(dest.clone());
        }
    }
    Some(())
}

fn owner_mode(name: &str, args: &[String], out: &mut Out) -> Option<()> {
    let syn = Syn {
        long_val: if name == "chown" {
            &["reference", "from"]
        } else {
            &["reference"]
        },
        modeish: name == "chmod",
        ..Syn::default()
    };
    let p = parse(args, &syn)?;
    out.writer = true;
    let skip = usize::from(p.last(&["--reference"]).is_none());
    for o in p.operands.iter().skip(skip) {
        out.write(o.clone());
    }
    Some(())
}

// ---------------------------------------------------------------- sed, perl, dd

fn sed(args: &[String], out: &mut Out) -> Option<()> {
    // BSD `-i ''`: the empty arg is the backup suffix.
    let mut v: Vec<String> = Vec::new();
    for (k, a) in args.iter().enumerate() {
        let after_bsd_i = k > 0
            && args[k - 1].starts_with('-')
            && !args[k - 1].starts_with("--")
            && args[k - 1].ends_with(['i', 'I'])
            && a.is_empty();
        if !after_bsd_i {
            v.push(a.clone());
        }
    }
    let syn = Syn {
        short_val: "efl",
        short_end: "iI",
        long_val: &["expression", "file", "line-length"],
        ..Syn::default()
    };
    let p = parse(&v, &syn)?;
    let in_place = p.has("-i") || p.has("-I") || p.has_long("in-place");
    if !in_place {
        return Some(());
    }
    out.writer = true;
    let scripted = p.has("-e") || p.has("-f") || p.has("--expression") || p.has("--file");
    if !scripted && p.operands.is_empty() {
        return None;
    }
    for f in p.operands.iter().skip(usize::from(!scripted)) {
        out.write(f.clone());
    }
    Some(())
}

// `-pie` means in-place with suffix `e`, as in perl itself.
fn perl(args: &[String], out: &mut Out) -> Option<()> {
    let (mut in_place, mut scripted) = (false, false);
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        i += 1;
        if a == "--" {
            break;
        }
        if !a.starts_with('-') || a.len() < 2 {
            i -= 1;
            break;
        }
        let body = &a[1..];
        let mut chars = body.char_indices();
        while let Some((j, c)) = chars.next() {
            let rest = &body[j + c.len_utf8()..];
            match c {
                'i' => {
                    in_place = true;
                    break;
                }
                'e' | 'E' => {
                    scripted = true;
                    if rest.is_empty() {
                        args.get(i)?;
                        i += 1;
                    }
                    break;
                }
                'I' => {
                    if rest.is_empty() {
                        args.get(i)?;
                        i += 1;
                    }
                    break;
                }
                'M' | 'm' | 'F' | 'x' | 'C' | 'd' | 'D' | 'V' => break,
                // `-l` and `-0` take only digits, then the cluster goes on.
                'l' | '0' => {
                    let digits = rest.chars().take_while(char::is_ascii_digit).count();
                    for _ in 0..digits {
                        chars.next();
                    }
                }
                _ => {}
            }
        }
    }
    if in_place {
        out.writer = true;
        for f in args.iter().skip(i + usize::from(!scripted)) {
            out.write(f.clone());
        }
    }
    Some(())
}

// ---------------------------------------------------------------- tar, unzip, curl, wget

const TAR_VAL: &str = "fCTXbLNIHVgK";

fn tar(args: &[String], out: &mut Out) -> Option<()> {
    let mut v: Vec<String> = Vec::new();
    // Old style `tar xzf a.tgz`: each value letter takes the next operand in order.
    if let Some(first) = args.first().filter(|a| !a.starts_with('-')) {
        let mut vals = args[1..].iter();
        let mut used = 0;
        for c in first.chars() {
            v.push(format!("-{c}"));
            if TAR_VAL.contains(c) {
                v.push(vals.next()?.clone());
                used += 1;
            }
        }
        v.extend(args[1 + used..].iter().cloned());
    } else {
        v.extend(args.iter().cloned());
    }
    let syn = Syn {
        short_val: TAR_VAL,
        long_val: &[
            "file",
            "directory",
            "files-from",
            "exclude-from",
            "exclude",
            "use-compress-program",
            "strip-components",
            "transform",
            "xform",
            "to-command",
            "format",
            "label",
            "listed-incremental",
            "starting-file",
            "blocking-factor",
            "newer",
            "newer-mtime",
            "owner",
            "group",
            "mode",
            "mtime",
            "suffix",
            "cd",
            "include",
            "options",
            "gid",
            "uid",
            "gname",
            "uname",
            "checkpoint-action",
            "rsh-command",
            "volno-file",
            "index-file",
            "tape-length",
            "pax-option",
        ],
        ..Syn::default()
    };
    let p = parse(&v, &syn)?;
    if !(p.has("-x") || p.has_long("extract") || p.has_long("get")) {
        return Some(());
    }
    let dirs = p.vals(&["-C", "--directory", "--cd"]);
    if dirs.is_empty() {
        out.write(".");
    }
    for d in dirs {
        out.write(d);
    }
    Some(())
}

fn unzip(args: &[String], out: &mut Out) -> Option<()> {
    let syn = Syn {
        short_val: "dxP",
        ..Syn::default()
    };
    let p = parse(args, &syn)?;
    // -l list, -t test, -p to stdout, -Z zipinfo, -v verbose list.
    if ["-l", "-t", "-p", "-Z", "-v"].iter().any(|f| p.has(f)) {
        return Some(());
    }
    out.write(p.last(&["-d"]).unwrap_or("."));
    Some(())
}

fn skip_dash(v: &str) -> bool {
    v == "-"
}

fn curl(args: &[String], out: &mut Out) -> Option<()> {
    let syn = Syn {
        short_val: "AbcCdDeEFHKmoPrtTuUwxXyYzQ",
        long_val: &[
            "output",
            "dump-header",
            "cookie-jar",
            "header",
            "data",
            "data-raw",
            "data-binary",
            "data-urlencode",
            "data-ascii",
            "user",
            "user-agent",
            "request",
            "url",
            "form",
            "referer",
            "proxy",
            "max-time",
            "connect-timeout",
            "retry",
            "retry-delay",
            "retry-max-time",
            "cacert",
            "cert",
            "key",
            "upload-file",
            "range",
            "write-out",
            "config",
            "output-dir",
            "trace",
            "trace-ascii",
            "cookie",
            "oauth2-bearer",
            "resolve",
            "connect-to",
            "interface",
            "limit-rate",
            "proxy-user",
            "continue-at",
            "capath",
            "json",
            "etag-save",
            "etag-compare",
            "proto",
        ],
        ..Syn::default()
    };
    let p = parse(args, &syn)?;
    let dir = p.last(&["--output-dir"]);
    for f in p.vals(&["-o", "--output"]) {
        if !skip_dash(f) {
            out.write(dir.map_or_else(|| f.to_string(), |d| join(d, f)));
        }
    }
    for f in p.vals(&[
        "-D",
        "--dump-header",
        "-c",
        "--cookie-jar",
        "--trace",
        "--trace-ascii",
    ]) {
        if !skip_dash(f) {
            out.write(f);
        }
    }
    // The remote basename lands in cwd (or --output-dir).
    if p.has("-O") || p.has_long("remote-name") || p.has_long("remote-name-all") {
        out.write(dir.unwrap_or("."));
    }
    Some(())
}

fn wget(args: &[String], out: &mut Out) -> Option<()> {
    let syn = Syn {
        short_val: "OPoaetTwQiBUlARDIX",
        short_end: "n",
        long_val: &[
            "output-document",
            "directory-prefix",
            "output-file",
            "append-output",
            "execute",
            "tries",
            "timeout",
            "wait",
            "user-agent",
            "header",
            "post-data",
            "post-file",
            "input-file",
            "save-cookies",
            "load-cookies",
            "referer",
            "user",
            "password",
            "http-user",
            "http-password",
            "limit-rate",
            "quota",
            "accept",
            "reject",
            "level",
        ],
        ..Syn::default()
    };
    let p = parse(args, &syn)?;
    match p.last(&["-O", "--output-document"]) {
        Some(f) if skip_dash(f) => {}
        Some(f) => out.write(f),
        None => out.write(p.last(&["-P", "--directory-prefix"]).unwrap_or(".")),
    }
    for f in p.vals(&[
        "-o",
        "--output-file",
        "-a",
        "--append-output",
        "--save-cookies",
    ]) {
        out.write(f);
    }
    Some(())
}

// ---------------------------------------------------------------- find, git

const FIND_VAL: &[&str] = &[
    "-name",
    "-iname",
    "-path",
    "-ipath",
    "-wholename",
    "-iwholename",
    "-regex",
    "-iregex",
    "-lname",
    "-ilname",
    "-type",
    "-xtype",
    "-user",
    "-group",
    "-uid",
    "-gid",
    "-perm",
    "-size",
    "-mtime",
    "-atime",
    "-ctime",
    "-mmin",
    "-amin",
    "-cmin",
    "-newer",
    "-anewer",
    "-cnewer",
    "-maxdepth",
    "-mindepth",
    "-samefile",
    "-printf",
    "-fstype",
    "-links",
    "-inum",
    "-regextype",
    "-used",
    "-context",
];

/// `find` expression primaries that start with `-f`, so they are not read as BSD `-f<path>`.
const FIND_F_PRIMARIES: &[&str] = &[
    "-false", "-flags", "-fls", "-follow", "-fprint", "-fprint0", "-fprintf", "-fstype",
];

/// Parses `find`'s pre-root flags and search roots, returning `(roots, follow_symlinks, next_idx)`.
fn find_roots(args: &[String]) -> Option<(Vec<String>, bool, usize)> {
    let mut roots: Vec<String> = Vec::new();
    let mut follow_symlinks = false;
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "--" {
            i += 1;
            break;
        }
        if a == "-D" {
            args.get(i + 1)?;
            i += 2;
            continue;
        }
        if a.starts_with("-D") || a.starts_with("-O") {
            i += 1;
            continue;
        }
        if a == "-files0-from" || a.starts_with("-files0-from=") || a.starts_with("--files0-from") {
            return None;
        }
        if FIND_F_PRIMARIES.contains(&a) {
            break;
        }
        // BSD/POSIX pre-root flags: `-H`, `-L`, `-P`, `-E`, `-X`, `-d`, `-s`, `-x`, and `-f path`,
        // standalone or clustered (`-Pf path`, `-f/path`).
        if let Some(body) = a.strip_prefix('-').filter(|b| !b.is_empty()) {
            let mut f_rest = None;
            let mut ok = true;
            let mut next_follow = follow_symlinks;
            for (j, c) in body.char_indices() {
                if c == 'f' {
                    f_rest = Some(&body[j + 1..]);
                    break;
                }
                match c {
                    'L' => next_follow = true,
                    'H' | 'P' => next_follow = false,
                    'E' | 'X' | 'd' | 's' | 'x' => {}
                    _ => {
                        ok = false;
                        break;
                    }
                }
            }
            if ok {
                follow_symlinks = next_follow;
                if let Some(rest) = f_rest {
                    if rest.is_empty() {
                        roots.push(args.get(i + 1)?.clone());
                        i += 2;
                    } else {
                        roots.push(rest.to_string());
                        i += 1;
                    }
                } else {
                    i += 1;
                }
                continue;
            }
        }
        break;
    }
    while i < args.len()
        && !(args[i].starts_with('-') || matches!(args[i].as_str(), "(" | ")" | "!" | ","))
    {
        roots.push(args[i].clone());
        i += 1;
    }
    if roots.is_empty() {
        roots.push(".".to_string());
    }
    Some((roots, follow_symlinks, i))
}

/// `find` tests that pick some files out of a tree. `-type` and the depth options don't count:
/// `find . -type f -delete` still empties the tree.
const FIND_FILTERS: &[&str] = &[
    "-name",
    "-iname",
    "-path",
    "-ipath",
    "-wholename",
    "-iwholename",
    "-regex",
    "-iregex",
    "-lname",
    "-ilname",
    "-mtime",
    "-atime",
    "-ctime",
    "-mmin",
    "-amin",
    "-cmin",
    "-newer",
    "-size",
    "-samefile",
    "-inum",
];

/// Whether the tests before a delete action limit it to some files. A negated test, a bare `*`
/// pattern and a top-level `-o` don't.
fn find_filters(tests: &[String]) -> bool {
    let mut filtered = false;
    let mut negate = false;
    // One entry per open paren: whether that group is negated.
    let mut groups: Vec<bool> = Vec::new();
    let mut i = 0;
    while i < tests.len() {
        let t = tests[i].as_str();
        i += 1;
        match t {
            "!" | "-not" => {
                negate = true;
                continue;
            }
            "(" => groups.push(negate),
            ")" => {
                groups.pop();
            }
            "-o" | "-or" | "," if groups.is_empty() => return false,
            // The command's own arguments are not tests.
            "-exec" | "-execdir" | "-ok" | "-okdir" => {
                while i < tests.len() && !matches!(tests[i].as_str(), ";" | "+") {
                    i += 1;
                }
            }
            "-empty" => filtered |= !negate && !groups.contains(&true),
            _ if FIND_VAL.contains(&t) || (t.starts_with("-newer") && t.len() == 8) => {
                let narrow = tests
                    .get(i)
                    .is_some_and(|v| v.chars().any(|c| !"*?./".contains(c)));
                let filter = FIND_FILTERS.contains(&t) || t.starts_with("-newer");
                filtered |= filter && narrow && !negate && !groups.contains(&true);
                i += 1;
            }
            _ => {}
        }
        negate = false;
    }
    filtered
}

fn find(args: &[String], out: &mut Out) -> Option<()> {
    let (roots, mut follow_symlinks, start) = find_roots(args)?;
    let mut i = start;
    let mut deleted = false;
    let mut exec_writer = false;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "-follow" => {
                follow_symlinks = true;
                i += 1;
            }
            "-delete" => {
                if !deleted {
                    let filtered = find_filters(&args[start..i]);
                    for r in &roots {
                        out.delete(r.clone(), filtered);
                    }
                    deleted = true;
                }
                i += 1;
            }
            "-exec" | "-execdir" | "-ok" | "-okdir" => {
                let execdir = matches!(a, "-execdir" | "-okdir");
                let mut j = i + 1;
                loop {
                    let t = args.get(j)?;
                    if t == ";" || (t == "+" && j > i + 1 && args[j - 1] == "{}") {
                        break;
                    }
                    j += 1;
                }
                let cmd = &args[i + 1..j];
                if cmd.is_empty() {
                    return None;
                }
                let mut inner = run(cmd, TAKEABLE);
                inner.input_args(|a| a.contains("{}"), false);
                out.commands.extend(inner.commands);
                out.take(inner.takeovers, i + 2);
                out.texts.extend(inner.texts);
                out.writer |= inner.writer;
                out.destructive |= inner.destructive;
                exec_writer |= inner.writer;
                let mut asked_rel = false;
                for item in inner.items {
                    match item {
                        Item::Path { path, access } if path.contains("{}") => {
                            if access == Access::Write && path.contains("{}/") {
                                out.ask("find -exec writer traverses past {}/".to_string());
                            }
                            for r in &roots {
                                out.items.push(Item::Path {
                                    path: r.clone(),
                                    access,
                                });
                            }
                        }
                        Item::Delete { path, .. } if path.contains("{}") => {
                            if path.contains("{}/") {
                                out.ask("find -exec writer traverses past {}/".to_string());
                            }
                            let filtered = find_filters(&args[start..i]);
                            for r in &roots {
                                out.delete(r.clone(), filtered);
                            }
                        }
                        Item::Path { path, .. } | Item::Delete { path, .. }
                            if execdir && !crate::paths::is_absolute_str(&path) =>
                        {
                            if !asked_rel {
                                out.ask(
                                    "find -execdir relative path runs in matched subdirectory"
                                        .to_string(),
                                );
                                asked_rel = true;
                            }
                        }
                        other => out.items.push(other),
                    }
                }
                i = j + 1;
            }
            "-fprint" | "-fprint0" | "-fls" | "-fprintf" => {
                out.write(args.get(i + 1)?.clone());
                i += if a == "-fprintf" { 3 } else { 2 };
            }
            _ if FIND_VAL.contains(&a) || (a.starts_with("-newer") && a.len() == 8) => i += 2,
            _ => i += 1,
        }
    }
    if follow_symlinks && (deleted || exec_writer) {
        out.ask("find -L follows symlinks".to_string());
    }
    Some(())
}

fn git(args: &[String], out: &mut Out) {
    let mut dir: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-C" => {
                if let Some(d) = args.get(i + 1) {
                    dir = Some(dir.map_or_else(|| d.clone(), |cur| join(&cur, d)));
                }
                i += 2;
            }
            "-c" | "--git-dir" | "--work-tree" | "--namespace" | "--config-env"
            | "--super-prefix" | "--attr-source" => i += 2,
            s if s.starts_with('-') => i += 1,
            _ => break,
        }
    }
    if args.get(i).is_some_and(|s| s == "clean") {
        out.write(dir.unwrap_or_else(|| ".".to_string()));
        out.destructive = true;
    }
}

// ---------------------------------------------------------------- wrappers

/// A command whose job is to start another one.
struct Starter {
    name: &'static str,
    /// Flags with a value. Options end at the first operand.
    syn: Syn,
    /// Short flags without a value.
    flags: &'static str,
    /// Long flags without a value, or with one only as `--name=v`.
    longs: &'static [&'static str],
}

const PLAIN: Syn = Syn {
    short_val: "",
    short_end: "",
    long_val: &[],
    stop: true,
    modeish: false,
};

/// A flag that is not listed makes the starter ask, since the command could begin anywhere after it.
const STARTERS: &[Starter] = &[
    Starter {
        name: "env",
        syn: Syn {
            short_val: "uCPSa",
            long_val: &["unset", "chdir", "split-string", "argv0"],
            ..PLAIN
        },
        flags: "i0v",
        longs: &[
            "ignore-environment",
            "null",
            "debug",
            "block-signal",
            "default-signal",
            "ignore-signal",
            "list-signal-handling",
            "help",
            "version",
        ],
    },
    Starter {
        name: "nice",
        syn: Syn {
            short_val: "n",
            long_val: &["adjustment"],
            ..PLAIN
        },
        // `-10` is the old form of `-n 10`.
        flags: "0123456789",
        longs: &["help", "version"],
    },
    Starter {
        name: "nohup",
        syn: PLAIN,
        flags: "",
        longs: &["help", "version"],
    },
    Starter {
        name: "time",
        syn: Syn {
            short_val: "fo",
            long_val: &["format", "output"],
            ..PLAIN
        },
        flags: "ahlpqvV",
        longs: &[
            "append",
            "portability",
            "quiet",
            "verbose",
            "help",
            "version",
        ],
    },
    Starter {
        name: "timeout",
        syn: Syn {
            short_val: "ks",
            long_val: &["kill-after", "signal"],
            ..PLAIN
        },
        flags: "fpv",
        longs: &[
            "foreground",
            "preserve-status",
            "verbose",
            "help",
            "version",
        ],
    },
    Starter {
        name: "stdbuf",
        syn: Syn {
            short_val: "ioe",
            long_val: &["input", "output", "error"],
            ..PLAIN
        },
        flags: "",
        longs: &["help", "version"],
    },
    Starter {
        name: "lockf",
        syn: Syn {
            short_val: "t",
            ..PLAIN
        },
        flags: "knsw",
        longs: &[],
    },
    Starter {
        name: "flock",
        syn: Syn {
            short_val: "wE",
            long_val: &["timeout", "wait", "conflict-exit-code"],
            ..PLAIN
        },
        flags: "sxeunoFhV",
        longs: &[
            "shared",
            "exclusive",
            "unlock",
            "nonblock",
            "nb",
            "close",
            "no-fork",
            "verbose",
            "help",
            "version",
        ],
    },
    Starter {
        name: "caffeinate",
        syn: Syn {
            short_val: "tw",
            ..PLAIN
        },
        flags: "dimsu",
        longs: &[],
    },
    Starter {
        name: "taskpolicy",
        syn: Syn {
            short_val: "dgcpmjPStl",
            ..PLAIN
        },
        flags: "bBasxX",
        longs: &[],
    },
    // Its flags are words, see `arch_command`.
    Starter {
        name: "arch",
        syn: PLAIN,
        flags: "",
        longs: &[],
    },
    Starter {
        name: "setsid",
        syn: PLAIN,
        flags: "cfwhV",
        longs: &["ctty", "fork", "wait", "help", "version"],
    },
    Starter {
        name: "ionice",
        syn: Syn {
            short_val: "cnpPu",
            long_val: &["class", "classdata", "pid", "pgid", "uid"],
            ..PLAIN
        },
        flags: "thV",
        longs: &["ignore", "help", "version"],
    },
    Starter {
        name: "chrt",
        syn: Syn {
            short_val: "TPD",
            long_val: &["sched-runtime", "sched-period", "sched-deadline"],
            ..PLAIN
        },
        flags: "abdfimoprRvhV",
        longs: &[
            "all-tasks",
            "batch",
            "deadline",
            "fifo",
            "idle",
            "max",
            "other",
            "pid",
            "rr",
            "reset-on-fork",
            "verbose",
            "help",
            "version",
        ],
    },
    Starter {
        name: "watch",
        syn: Syn {
            short_val: "nq",
            short_end: "d",
            long_val: &["interval", "equexit"],
            ..PLAIN
        },
        flags: "bcCegprtwxhv",
        longs: &[
            "beep",
            "color",
            "no-color",
            "differences",
            "errexit",
            "chgexit",
            "exec",
            "precise",
            "no-rerun",
            "no-title",
            "no-wrap",
            "help",
            "version",
        ],
    },
    Starter {
        name: "parallel",
        syn: Syn {
            short_val: "jnNLPIa",
            long_val: &[
                "jobs",
                "max-procs",
                "max-args",
                "max-replace-args",
                "max-lines",
                "arg-file",
                "colsep",
                "delay",
                "halt",
                "joblog",
                "retries",
                "tagstring",
                "timeout",
            ],
            ..PLAIN
        },
        flags: "0kmtuvX",
        longs: &[
            "bar",
            "dry-run",
            "eta",
            "group",
            "keep-order",
            "line-buffer",
            "no-notice",
            "no-run-if-empty",
            "null",
            "progress",
            "tag",
            "ungroup",
            "verbose",
            "will-cite",
            "help",
            "version",
        ],
    },
    Starter {
        name: "script",
        syn: Syn {
            // BSD `-t SECONDS`. On Linux `-t` has another meaning, so there it asks.
            short_val: if cfg!(target_os = "linux") { "c" } else { "ct" },
            long_val: &["command"],
            ..PLAIN
        },
        flags: "aeFfkqr",
        longs: &["append", "return", "flush", "quiet", "help", "version"],
    },
];

impl Starter {
    /// `None` when a flag is unknown or lacks its value.
    fn parse(&self, args: &[String]) -> Option<Parsed> {
        let p = parse(args, &self.syn)?;
        let known = |o: &Opt| match o.name.strip_prefix("--") {
            Some(long) => self.longs.contains(&long) || self.syn.long_val.contains(&long),
            None => o.name[1..].chars().all(|c| {
                self.flags.contains(c)
                    || self.syn.short_val.contains(c)
                    || self.syn.short_end.contains(c)
            }),
        };
        p.opts.iter().all(known).then_some(p)
    }
}

/// Adds the items of the command that `st` starts, and the starter's own paths. `Some(false)` when
/// it starts none, `None` when its args can't be read.
fn starter(st: &Starter, args: &[String], out: &mut Out) -> Option<bool> {
    if st.name == "arch" {
        let cmd = arch_command(args)?;
        if !cmd.is_empty() {
            out.inner_tail(args, cmd);
        }
        return Some(!cmd.is_empty());
    }
    let p = st.parse(args)?;
    let ops = &p.operands[..];
    match st.name {
        "env" => return env(args, &p, out),
        "parallel" => return parallel(args, &p, out),
        "time" => {
            for f in p.vals(&["-o", "--output"]) {
                out.write(f);
            }
        }
        // These act on running processes.
        "ionice"
            if ["-p", "-P", "-u", "--pid", "--pgid", "--uid"]
                .iter()
                .any(|f| p.has(f)) =>
        {
            return Some(false);
        }
        "chrt" if p.has("-p") || p.has("--pid") => return Some(false),
        "taskpolicy" if p.has("-p") => return Some(false),
        "script" => {
            let sh = p.last(&["-c", "--command"]);
            if sh.is_some() || ops.len() > 1 {
                out.write(ops.first().map_or("typescript", String::as_str));
            }
            if let Some(sh) = sh {
                shell_string(sh, out);
                return Some(true);
            }
        }
        "lockf" | "flock" if ops.len() > 1 => {
            out.write(ops[0].clone());
            if st.name == "flock" && matches!(ops[1].as_str(), "-c" | "--command") {
                let at = 1 + args.len() - ops.len() + 2;
                out.line(ops.get(2)?, at, at + 1);
                return Some(true);
            }
        }
        "watch" if !p.has("-x") && !p.has("--exec") && !ops.is_empty() => {
            // watch hands the joined words to `sh -c`.
            let text = ops.join(" ");
            let (from, to) = (1 + args.len() - ops.len(), 1 + args.len());
            match plain_words(&text, "") {
                Some(words) => {
                    let inner = run(&words, TAKEABLE);
                    if inner.takeovers.is_empty() {
                        out.merge(inner, 0);
                    } else {
                        out.line(&text, from, to);
                    }
                }
                None => out.line(&text, from, to),
            }
            return Some(true);
        }
        _ => {}
    }
    // Operands before the command: a duration, a priority or a file.
    let lead = usize::from(matches!(
        st.name,
        "timeout" | "chrt" | "lockf" | "flock" | "script"
    ));
    // Newer versions of chrt take the priority as optional.
    if st.name == "chrt" && ops.first().is_some_and(|a| a.parse::<u32>().is_err()) {
        return None;
    }
    if ops.len() <= lead {
        return Some(false);
    }
    out.inner_tail(args, &ops[lead..]);
    Some(true)
}

/// A command line that the starter hands to a shell outside safesh.
fn shell_string(text: &str, out: &mut Out) {
    out.inner(&["sh".to_string(), "-c".to_string(), text.to_string()]);
}

/// The words of a shell command line, when it has only plain words: no quoting, expansion,
/// operator or assignment. `extra` lists more characters to accept.
fn plain_words(text: &str, extra: &str) -> Option<Vec<String>> {
    let plain =
        |c: char| c.is_ascii_alphanumeric() || " _-./=:,@%+".contains(c) || extra.contains(c);
    let words: Vec<String> = text.split_ascii_whitespace().map(str::to_string).collect();
    (text.chars().all(plain) && !words.first()?.contains('=')).then_some(words)
}

/// What follows the flags of macOS `arch`.
fn arch_command(args: &[String]) -> Option<&[String]> {
    let mut i = 0;
    while let Some(a) = args.get(i).filter(|a| a.starts_with('-')) {
        i += match a.as_str() {
            "-32" | "-64" | "-c" | "-h" | "-i386" | "-x86_64" | "-x86_64h" | "-arm64"
            | "-arm64e" | "--help" | "--version" => 1,
            "-arch" | "-d" | "-e" => 2,
            _ => return None,
        };
    }
    args.get(i..)
}

fn env(args: &[String], p: &Parsed, out: &mut Out) -> Option<bool> {
    if p.has("-S") || p.has("--split-string") {
        return None;
    }
    let mut rest = &p.operands[..];
    if rest.first().is_some_and(|a| a == "-") {
        rest = &rest[1..];
    }
    while rest
        .first()
        .is_some_and(|a| a.contains('=') && !a.starts_with('='))
    {
        rest = &rest[1..];
    }
    if rest.is_empty() {
        return Some(false);
    }
    let mut inner = run(rest, TAKEABLE);
    if let Some(dir) = p.last(&["-C", "--chdir"]) {
        for item in &mut inner.items {
            if let Item::Path { path, .. }
            | Item::Delete { path, .. }
            | Item::RunScript { script: path, .. } = item
            {
                *path = join(dir, path);
            }
        }
    }
    out.merge(inner, 1 + args.len() - rest.len());
    Some(true)
}

/// GNU parallel: the words before `:::` make the command, and each input is added to it.
fn parallel(args: &[String], p: &Parsed, out: &mut Out) -> Option<bool> {
    for f in p.vals(&["-a", "--arg-file"]) {
        out.read(f);
    }
    for f in p.vals(&["--joblog"]) {
        out.write(f);
    }
    let is_input = |a: &String| matches!(a.as_str(), ":::" | "::::" | ":::+" | "::::+");
    // With `--`, moreutils parallel takes whole commands from the args.
    if args.iter().take_while(|a| !is_input(a)).any(|a| a == "--") {
        return None;
    }
    let cmd: Vec<_> = p
        .operands
        .iter()
        .take_while(|a| !is_input(a))
        .cloned()
        .collect();
    // No command: the inputs are the commands. `{= =}` holds perl code.
    let text = cmd.join(" ");
    let mut words = plain_words(&text, "{}").filter(|_| !text.contains("{="))?;
    if !text.contains('{') {
        words.push("{}".to_string());
    }
    let mut inner = run(&words, Nest::Out);
    inner.input_args(|a| a.contains('{'), false);
    if hides_command(&inner) {
        out.commands.extend(inner.commands);
        return None;
    }
    out.items.extend(inner.items);
    out.commands.extend(inner.commands);
    if inner.writer {
        out.ask(format!(
            "parallel {}: paths come from input",
            base(&words[0])
        ));
    }
    out.writer |= inner.writer;
    out.destructive |= inner.destructive;
    Some(true)
}

fn xargs(args: &[String], out: &mut Out) -> Option<()> {
    let syn = Syn {
        short_val: "ILnPsdEaJRS",
        short_end: "ile",
        long_val: &[
            "arg-file",
            "delimiter",
            "max-args",
            "max-procs",
            "max-lines",
            "max-chars",
            "process-slot-var",
        ],
        stop: true,
        ..Syn::default()
    };
    let p = parse(args, &syn)?;
    if p.operands.is_empty() {
        let mut inner = run(&["echo".to_string()], Nest::Out);
        inner.input_args(|_| false, true);
        out.merge(inner, 0);
        return Some(());
    }
    let replace = p
        .last(&["-I", "-i", "-J", "--replace"])
        .or_else(|| (p.has("-i") || p.has("--replace")).then_some("{}"));
    let cmd = &p.operands;
    let mut inner = run(cmd, TAKEABLE);
    inner.input_args(
        |a| replace.is_some_and(|r| a.contains(r)),
        replace.is_none(),
    );
    // The input would name the command, or become part of one.
    if hides_command(&inner) || matches!(inner.items[..], [Item::Run(_)]) && is_starter(&cmd[0]) {
        out.commands.extend(inner.commands);
        out.ask(format!(
            "xargs {}: the command comes from input",
            base(&cmd[0])
        ));
        return Some(());
    }
    if inner.writer {
        inner
            .items
            .retain(|i| !matches!(i, Item::Path { .. } | Item::Delete { .. }));
        inner.items.push(Item::Ask(format!(
            "xargs {}: paths come from input",
            base(&cmd[0])
        )));
    }
    out.merge(inner, 1 + args.len() - cmd.len());
    Some(())
}

fn is_starter(prog: &str) -> bool {
    STARTERS.iter().any(|s| s.name == base(prog))
}

/// Whether words added at the end could add to a shell line, or to tmux commands.
fn hides_command(inner: &Out) -> bool {
    inner
        .takeovers
        .iter()
        .any(|t| matches!(t, Takeover::Line { .. }))
        || inner
            .items
            .iter()
            .any(|i| matches!(i, Item::Run(p) if base(p) == "tmux"))
}

fn sudo(name: &str, args: &[String], out: &mut Out) -> Option<()> {
    out.ask(format!("{name} runs as another user"));
    let syn = Syn {
        short_val: "uCDgGhpPrtTUc",
        long_val: &[
            "user",
            "group",
            "close-from",
            "chdir",
            "host",
            "prompt",
            "role",
            "type",
            "command-timeout",
            "other-user",
            "chroot",
        ],
        stop: true,
        ..Syn::default()
    };
    let p = parse(args, &syn)?;
    // Shell, edit, list and validate modes name no command.
    if ["-i", "-s", "-e", "-l", "-V", "-v", "-K"]
        .iter()
        .any(|f| p.has(f))
        || ["login", "shell", "edit", "list"]
            .iter()
            .any(|f| p.has_long(f))
    {
        return Some(());
    }
    let mut rest = &p.operands[..];
    while rest
        .first()
        .is_some_and(|a| a.contains('=') && !a.starts_with('='))
    {
        rest = &rest[1..];
    }
    if !rest.is_empty() {
        out.inner(rest);
    }
    Some(())
}
