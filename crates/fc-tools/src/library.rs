//! The library: provider contracts and skills as a read-only, in-memory file tree, and a tiny
//! interpreter for shell-like commands over it.
//!
//! Nothing is executed outside this module: there is no process, no file system and no network.
//! A command is a pipeline of the built-ins below; any other shell syntax is refused.

use std::collections::{BTreeMap, BTreeSet};

use regex::{Regex, RegexBuilder};
use serde_json::Value;

/// Bytes of output a command returns; the rest is cut and `truncated` is set.
const MAX_OUTPUT: usize = 64 * 1024;
/// Bytes one stage may hand to the next.
const MAX_STAGE: usize = 4 * 1024 * 1024;
const MAX_STAGES: usize = 16;
const MAX_XARGS_RUNS: usize = 256;
const COMMANDS: &str = "ls, cat, grep, find, head, tail, wc, sort, uniq, cut, tr, sed, jq, xargs";

/// What a command printed.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Output {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
    pub truncated: bool,
}

/// The file tree: absolute path to content. Directories are implied by the files under them.
#[derive(Debug, Clone, Default)]
pub struct Fs {
    files: BTreeMap<String, String>,
    dirs: BTreeSet<String>,
}

impl Fs {
    /// Add a file and the directories above it.
    pub fn add(&mut self, path: &str, content: String) {
        let mut dir = path;
        while let Some((parent, _)) = dir.rsplit_once('/') {
            self.dirs
                .insert(if parent.is_empty() { "/" } else { parent }.to_string());
            dir = parent;
        }
        self.files.insert(path.to_string(), content);
    }

    fn is_dir(&self, path: &str) -> bool {
        self.dirs.contains(path)
    }

    /// Every path at or under `root`, sorted.
    fn under<'a>(&'a self, root: &'a str) -> impl Iterator<Item = &'a str> {
        let prefix = format!("{}/", root.trim_end_matches('/'));
        let mut all: Vec<&str> = self
            .files
            .keys()
            .chain(&self.dirs)
            .map(String::as_str)
            .filter(|p| *p == root || p.starts_with(&prefix))
            .collect();
        all.sort_unstable();
        all.into_iter()
    }

    /// Names directly inside `dir`; directories end with `/`.
    fn children(&self, dir: &str) -> Vec<String> {
        let prefix = format!("{}/", dir.trim_end_matches('/'));
        self.under(dir)
            .filter_map(|p| p.strip_prefix(&prefix))
            .filter(|rest| !rest.is_empty() && !rest.contains('/'))
            .map(|name| {
                let slash = if self.is_dir(&format!("{prefix}{name}")) {
                    "/"
                } else {
                    ""
                };
                format!("{name}{slash}")
            })
            .collect()
    }
}

/// An absolute, normalized path. The working directory is `/`.
fn absolute(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            p => parts.push(p),
        }
    }
    format!("/{}", parts.join("/"))
}

fn glob(pattern: &str, ignore_case: bool) -> Option<Regex> {
    let mut re = String::from("^");
    for c in pattern.chars() {
        match c {
            '*' => re.push_str("[^/]*"),
            '?' => re.push_str("[^/]"),
            c => re.push_str(&regex::escape(&c.to_string())),
        }
    }
    re.push('$');
    RegexBuilder::new(&re)
        .case_insensitive(ignore_case)
        .build()
        .ok()
}

/// One word of a command, and whether it may be expanded as a path pattern.
type Word = (String, bool);

fn end_word(word: &mut String, started: &mut bool, pattern: &mut bool, stages: &mut [Vec<Word>]) {
    if *started && let Some(stage) = stages.last_mut() {
        stage.push((std::mem::take(word), *pattern));
    }
    (*started, *pattern) = (false, false);
}

/// Split a command into pipeline stages of words. Quotes group; only `|` joins commands.
fn parse(command: &str) -> Result<Vec<Vec<Word>>, String> {
    let unsupported = |what: &str| {
        format!("unsupported syntax `{what}`: a command is built-ins joined by pipes (|)")
    };
    let mut stages = vec![Vec::new()];
    let (mut word, mut started, mut pattern) = (String::new(), false, false);
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' | '\n' => end_word(&mut word, &mut started, &mut pattern, &mut stages),
            '|' if chars.peek() == Some(&'|') => return Err(unsupported("||")),
            '|' => {
                end_word(&mut word, &mut started, &mut pattern, &mut stages);
                stages.push(Vec::new());
            }
            '\'' | '"' => {
                started = true;
                loop {
                    match chars.next() {
                        None => return Err("unterminated quote".into()),
                        Some(q) if q == c => break,
                        Some('\\') if c == '"' => match chars.next() {
                            Some(e @ ('"' | '\\' | '$' | '`')) => word.push(e),
                            Some(e) => word.extend(['\\', e]),
                            None => return Err("unterminated quote".into()),
                        },
                        Some('$' | '`') if c == '"' => return Err(unsupported("$")),
                        Some(other) => word.push(other),
                    }
                }
            }
            '\\' => {
                started = true;
                word.extend(chars.next());
            }
            ';' | '&' | '>' | '<' | '`' | '$' | '(' | ')' => {
                return Err(unsupported(&c.to_string()));
            }
            c => {
                started = true;
                pattern |= matches!(c, '*' | '?');
                word.push(c);
            }
        }
    }
    end_word(&mut word, &mut started, &mut pattern, &mut stages);
    if stages.iter().any(Vec::is_empty) {
        return Err("empty command".into());
    }
    if stages.len() > MAX_STAGES {
        return Err(format!("more than {MAX_STAGES} commands in one pipeline"));
    }
    Ok(stages)
}

/// A `find` test on a path and its depth below the starting point.
type Check<'a> = Box<dyn Fn(&str, usize) -> bool + 'a>;

/// What one built-in printed: stdout, stderr, exit code.
type Ran = (String, String, i32);

fn fail(code: i32, message: impl Into<String>) -> Ran {
    (String::new(), format!("{}\n", message.into()), code)
}

/// Short flags (`-rn`) of `args` as characters, and the other arguments. Flags in `valued`
/// take a value (`-n 5` or `-n5`), returned with them.
fn flags<'a>(args: &'a [String], valued: &str) -> (Vec<(char, Option<&'a str>)>, Vec<&'a str>) {
    let (mut found, mut rest) = (Vec::new(), Vec::new());
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        i += 1;
        let Some(letters) = arg.strip_prefix('-').filter(|l| !l.is_empty() && *l != "-") else {
            rest.push(arg);
            continue;
        };
        if letters.bytes().all(|b| b.is_ascii_digit()) {
            found.push(('n', Some(letters)));
            continue;
        }
        for (at, flag) in letters.char_indices() {
            if valued.contains(flag) {
                let attached = &letters[at + flag.len_utf8()..];
                let value = if attached.is_empty() {
                    i += 1;
                    args.get(i - 1).map(String::as_str)
                } else {
                    Some(attached)
                };
                found.push((flag, value));
                break;
            }
            found.push((flag, None));
        }
    }
    (found, rest)
}

struct Shell<'a> {
    fs: &'a Fs,
    xargs_runs: usize,
}

impl Shell<'_> {
    /// The text of each named file, or of stdin when none is named.
    fn inputs(
        &self,
        name: &str,
        files: &[&str],
        stdin: &str,
    ) -> Result<Vec<(String, String)>, Ran> {
        if files.is_empty() {
            return Ok(vec![(String::new(), stdin.to_string())]);
        }
        let mut out = Vec::new();
        for file in files {
            let path = absolute(file);
            match self.fs.files.get(&path) {
                Some(text) => out.push((path, text.clone())),
                None if self.fs.is_dir(&path) => {
                    return Err(fail(1, format!("{name}: {file}: Is a directory")));
                }
                None => {
                    return Err(fail(
                        1,
                        format!("{name}: {file}: No such file or directory"),
                    ));
                }
            }
        }
        Ok(out)
    }

    fn run(&mut self, name: &str, args: &[String], stdin: &str) -> Ran {
        match name {
            "ls" => self.ls(args),
            "cat" => self.cat(args, stdin),
            "grep" => self.grep(args, stdin),
            "find" => self.find(args),
            "head" | "tail" => self.head_tail(name, args, stdin),
            "wc" => self.wc(args, stdin),
            "sort" => self.sort(args, stdin),
            "uniq" => self.uniq(args, stdin),
            "cut" => self.cut(args, stdin),
            "tr" => tr(args, stdin),
            "sed" => self.sed(args, stdin),
            "jq" => self.jq(args, stdin),
            "xargs" => self.xargs(args, stdin),
            other => fail(
                127,
                format!("{other}: command not found. Available: {COMMANDS}"),
            ),
        }
    }

    fn ls(&self, args: &[String]) -> Ran {
        let (found, mut paths) = flags(args, "");
        let recursive = found.iter().any(|(f, _)| *f == 'R');
        if paths.is_empty() {
            paths.push("/");
        }
        let (mut out, mut err, mut code) = (String::new(), String::new(), 0);
        let titled = paths.len() > 1 || recursive;
        for path in paths {
            let root = absolute(path);
            if self.fs.files.contains_key(&root) {
                out.push_str(&format!("{root}\n"));
                continue;
            }
            if !self.fs.is_dir(&root) {
                err.push_str(&format!("ls: {path}: No such file or directory\n"));
                code = 2;
                continue;
            }
            let dirs: Vec<&str> = if recursive {
                self.fs.under(&root).filter(|p| self.fs.is_dir(p)).collect()
            } else {
                vec![&root]
            };
            for dir in dirs {
                if titled {
                    out.push_str(&format!("{dir}:\n"));
                }
                for child in self.fs.children(dir) {
                    out.push_str(&format!("{child}\n"));
                }
                if titled {
                    out.push('\n');
                }
            }
        }
        (out, err, code)
    }

    fn cat(&self, args: &[String], stdin: &str) -> Ran {
        let (_, files) = flags(args, "");
        match self.inputs("cat", &files, stdin) {
            Ok(texts) => (
                texts.into_iter().map(|(_, t)| t).collect(),
                String::new(),
                0,
            ),
            Err(e) => e,
        }
    }

    fn grep(&self, args: &[String], stdin: &str) -> Ran {
        let (found, mut rest) = flags(args, "e");
        let has = |c: char| found.iter().any(|(f, _)| *f == c);
        if let Some((bad, _)) = found.iter().find(|(f, _)| !"irRlnvcEFhHe".contains(*f)) {
            return fail(
                2,
                format!(
                    "grep: unsupported option -{bad} (available: -i -r -l -n -v -c -E -F -h -e)"
                ),
            );
        }
        let pattern = match found.iter().find(|(f, _)| *f == 'e') {
            Some((_, value)) => value.unwrap_or_default(),
            None if rest.is_empty() => return fail(2, "grep: a pattern is required"),
            None => rest.remove(0),
        };
        let source = if has('F') {
            regex::escape(pattern)
        } else {
            pattern.to_string()
        };
        let Ok(re) = RegexBuilder::new(&source)
            .case_insensitive(has('i'))
            .build()
        else {
            return fail(2, format!("grep: invalid pattern `{pattern}`"));
        };
        let recursive = has('r') || has('R');
        if recursive && rest.is_empty() {
            rest.push("/");
        }
        let mut texts: Vec<(String, &str)> = Vec::new();
        let mut err = String::new();
        if rest.is_empty() {
            texts.push((String::new(), stdin));
        }
        for path in &rest {
            let root = absolute(path);
            if let Some(text) = self.fs.files.get(&root) {
                texts.push((root, text));
            } else if !self.fs.is_dir(&root) {
                err.push_str(&format!("grep: {path}: No such file or directory\n"));
            } else if recursive {
                for file in self.fs.under(&root) {
                    if let Some(text) = self.fs.files.get(file) {
                        texts.push((file.to_string(), text));
                    }
                }
            } else {
                err.push_str(&format!("grep: {path}: Is a directory\n"));
            }
        }
        let named = !has('h') && (has('H') || recursive || texts.len() > 1);
        let (mut out, mut any) = (String::new(), false);
        for (file, text) in texts {
            let hits: Vec<(usize, &str)> = text
                .lines()
                .enumerate()
                .filter(|(_, line)| re.is_match(line) != has('v'))
                .collect();
            any |= !hits.is_empty();
            let prefix = if named {
                format!("{file}:")
            } else {
                String::new()
            };
            if has('l') {
                if !hits.is_empty() {
                    out.push_str(&format!("{file}\n"));
                }
            } else if has('c') {
                out.push_str(&format!("{prefix}{}\n", hits.len()));
            } else {
                for (n, line) in hits {
                    let number = if has('n') {
                        format!("{}:", n + 1)
                    } else {
                        String::new()
                    };
                    out.push_str(&format!("{prefix}{number}{line}\n"));
                }
            }
        }
        let code = if !err.is_empty() { 2 } else { i32::from(!any) };
        (out, err, code)
    }

    fn find(&self, args: &[String]) -> Ran {
        let split = args
            .iter()
            .position(|a| a.starts_with('-'))
            .unwrap_or(args.len());
        let (roots, mut tests) = (&args[..split], args[split..].iter());
        let mut checks: Vec<Check<'_>> = Vec::new();
        while let Some(test) = tests.next() {
            let Some(value) = tests.next() else {
                return fail(1, format!("find: {test} needs a value"));
            };
            let pattern = |ignore_case| {
                glob(value, ignore_case)
                    .ok_or_else(|| fail(1, format!("find: bad pattern {value}")))
            };
            let name = |p: &str| p.rsplit('/').next().unwrap_or_default().to_string();
            match (test.as_str(), value.as_str()) {
                ("-name" | "-iname", _) => match pattern(test == "-iname") {
                    Ok(re) => checks.push(Box::new(move |p, _| re.is_match(&name(p)))),
                    Err(e) => return e,
                },
                // `*` in -path crosses directories, as in find.
                ("-path", _) => {
                    let any = regex::escape(value)
                        .replace("\\*", ".*")
                        .replace("\\?", ".");
                    match Regex::new(&format!("^{any}$")) {
                        Ok(re) => checks.push(Box::new(move |p, _| re.is_match(p))),
                        Err(_) => return fail(1, format!("find: bad pattern {value}")),
                    }
                }
                ("-type", "f") => checks.push(Box::new(|p, _| !self.fs.is_dir(p))),
                ("-type", "d") => checks.push(Box::new(|p, _| self.fs.is_dir(p))),
                ("-maxdepth", depth) => match depth.parse::<usize>() {
                    Ok(max) => checks.push(Box::new(move |_, depth| depth <= max)),
                    Err(_) => return fail(1, "find: -maxdepth needs a number"),
                },
                _ => {
                    return fail(
                        1,
                        format!(
                            "find: unsupported test {test} {value} (available: -name -iname -path -type f|d -maxdepth)"
                        ),
                    );
                }
            }
        }
        let (mut out, mut err, mut code) = (String::new(), String::new(), 0);
        let default = ["/".to_string()];
        for root in if roots.is_empty() {
            &default[..]
        } else {
            roots
        } {
            let top = absolute(root);
            if !self.fs.is_dir(&top) && !self.fs.files.contains_key(&top) {
                err.push_str(&format!("find: {root}: No such file or directory\n"));
                code = 1;
                continue;
            }
            let base = top.matches('/').count() - usize::from(top == "/");
            for path in self.fs.under(&top) {
                let depth = path.matches('/').count() - usize::from(path == "/") - base;
                if checks.iter().all(|check| check(path, depth)) {
                    out.push_str(&format!("{path}\n"));
                }
            }
        }
        (out, err, code)
    }

    fn head_tail(&self, name: &str, args: &[String], stdin: &str) -> Ran {
        let (found, files) = flags(args, "n");
        let count = match found.iter().find(|(f, _)| *f == 'n') {
            None => 10,
            Some((_, value)) => match value.and_then(|v| v.parse::<usize>().ok()) {
                Some(n) => n,
                None => return fail(1, format!("{name}: -n needs a number")),
            },
        };
        let texts = match self.inputs(name, &files, stdin) {
            Ok(texts) => texts,
            Err(e) => return e,
        };
        let titled = texts.len() > 1;
        let mut out = String::new();
        for (file, text) in texts {
            if titled {
                out.push_str(&format!("==> {file} <==\n"));
            }
            let lines: Vec<&str> = text.lines().collect();
            let kept = if name == "head" {
                &lines[..count.min(lines.len())]
            } else {
                &lines[lines.len().saturating_sub(count)..]
            };
            for line in kept {
                out.push_str(&format!("{line}\n"));
            }
        }
        (out, String::new(), 0)
    }

    fn wc(&self, args: &[String], stdin: &str) -> Ran {
        let (found, files) = flags(args, "");
        let texts = match self.inputs("wc", &files, stdin) {
            Ok(texts) => texts,
            Err(e) => return e,
        };
        let want = |c: char| found.is_empty() || found.iter().any(|(f, _)| *f == c);
        let mut out = String::new();
        for (file, text) in texts {
            let counts = [
                ('l', text.lines().count()),
                ('w', text.split_whitespace().count()),
                ('c', text.len()),
            ];
            let shown: Vec<String> = counts
                .iter()
                .filter(|(c, _)| want(*c))
                .map(|(_, n)| n.to_string())
                .collect();
            out.push_str(format!("{} {file}", shown.join(" ")).trim_end());
            out.push('\n');
        }
        (out, String::new(), 0)
    }

    fn lines(&self, name: &str, files: &[&str], stdin: &str) -> Result<Vec<String>, Ran> {
        let texts = self.inputs(name, files, stdin)?;
        let lines = texts
            .iter()
            .flat_map(|(_, t)| t.lines().map(str::to_string));
        Ok(lines.collect())
    }

    fn sort(&self, args: &[String], stdin: &str) -> Ran {
        let (found, files) = flags(args, "");
        let has = |c: char| found.iter().any(|(f, _)| *f == c);
        let mut lines = match self.lines("sort", &files, stdin) {
            Ok(lines) => lines,
            Err(e) => return e,
        };
        if has('n') {
            let number = |s: &String| {
                let digits = s.trim_start();
                let end = digits
                    .find(|c: char| !(c.is_ascii_digit() || matches!(c, '-' | '.')))
                    .unwrap_or(digits.len());
                digits[..end].parse::<f64>().unwrap_or(0.0)
            };
            lines.sort_by(|a, b| number(a).total_cmp(&number(b)).then_with(|| a.cmp(b)));
        } else {
            lines.sort();
        }
        if has('u') {
            lines.dedup();
        }
        if has('r') {
            lines.reverse();
        }
        (
            lines.iter().map(|l| format!("{l}\n")).collect(),
            String::new(),
            0,
        )
    }

    fn uniq(&self, args: &[String], stdin: &str) -> Ran {
        let (found, files) = flags(args, "");
        let lines = match self.lines("uniq", &files, stdin) {
            Ok(lines) => lines,
            Err(e) => return e,
        };
        let mut runs: Vec<(usize, String)> = Vec::new();
        for line in lines {
            match runs.last_mut() {
                Some((n, last)) if *last == line => *n += 1,
                _ => runs.push((1, line)),
            }
        }
        let counted = found.iter().any(|(f, _)| *f == 'c');
        let show = |(n, line): &(usize, String)| {
            if counted {
                format!("{n:>7} {line}\n")
            } else {
                format!("{line}\n")
            }
        };
        (runs.iter().map(show).collect(), String::new(), 0)
    }

    fn cut(&self, args: &[String], stdin: &str) -> Ran {
        let (found, files) = flags(args, "df");
        let value = |c: char| found.iter().find(|(f, _)| *f == c).and_then(|(_, v)| *v);
        let delimiter = value('d').unwrap_or("\t");
        let Some(list) = value('f') else {
            return fail(1, "cut: -f LIST is required (with -d for the delimiter)");
        };
        // Each range as (first, last), counted from 1.
        let mut ranges = Vec::new();
        for part in list.split(',') {
            let (from, to) = part.split_once('-').unwrap_or((part, part));
            let bound = |s: &str, open: usize| {
                if s.is_empty() {
                    Some(open)
                } else {
                    s.parse::<usize>().ok().filter(|n| *n > 0)
                }
            };
            match (bound(from, 1), bound(to, usize::MAX)) {
                (Some(a), Some(b)) => ranges.push((a, b)),
                _ => return fail(1, format!("cut: bad field list {list}")),
            }
        }
        let lines = match self.lines("cut", &files, stdin) {
            Ok(lines) => lines,
            Err(e) => return e,
        };
        let mut out = String::new();
        for line in lines {
            let fields: Vec<&str> = line
                .split(delimiter)
                .enumerate()
                .filter(|(i, _)| ranges.iter().any(|(a, b)| (*a..=*b).contains(&(i + 1))))
                .map(|(_, f)| f)
                .collect();
            out.push_str(&format!("{}\n", fields.join(delimiter)));
        }
        (out, String::new(), 0)
    }

    fn sed(&self, args: &[String], stdin: &str) -> Ran {
        let (found, mut rest) = flags(args, "e");
        let quiet = found.iter().any(|(f, _)| *f == 'n');
        let script = match found.iter().find(|(f, _)| *f == 'e') {
            Some((_, value)) => value.unwrap_or_default(),
            None if rest.is_empty() => return fail(1, "sed: a script is required"),
            None => rest.remove(0),
        };
        let edit = match Edit::parse(script) {
            Ok(edit) => edit,
            Err(e) => return fail(1, format!("sed: {e}")),
        };
        let lines = match self.lines("sed", &rest, stdin) {
            Ok(lines) => lines,
            Err(e) => return e,
        };
        let mut out = String::new();
        for (i, line) in lines.iter().enumerate() {
            let selected = edit.address.selects(i + 1, line);
            match (&edit.action, selected) {
                (Action::Delete, true) => continue,
                (Action::Print, true) => out.push_str(&format!("{line}\n")),
                (Action::Substitute(re, to, all), true) => {
                    let limit = usize::from(!*all);
                    let changed = re.replacen(line, limit, to.as_str());
                    if !quiet {
                        out.push_str(&format!("{changed}\n"));
                    }
                    continue;
                }
                _ => {}
            }
            if !quiet {
                out.push_str(&format!("{line}\n"));
            }
        }
        (out, String::new(), 0)
    }

    fn jq(&self, args: &[String], stdin: &str) -> Ran {
        let (found, mut rest) = flags(args, "");
        let has = |c: char| found.iter().any(|(f, _)| *f == c);
        if rest.is_empty() {
            return fail(2, "jq: a filter is required");
        }
        let filter = rest.remove(0);
        let texts = match self.inputs("jq", &rest, stdin) {
            Ok(texts) => texts,
            Err(e) => return e,
        };
        let mut out = String::new();
        for (_, text) in texts {
            for value in serde_json::Deserializer::from_str(&text).into_iter::<Value>() {
                let Ok(value) = value else {
                    return (out, "jq: the input is not JSON\n".into(), 2);
                };
                let results = match crate::jq::eval(filter, value) {
                    Ok(results) => results,
                    Err(e) => return (out, format!("{e}\n"), 5),
                };
                for result in results {
                    let shown = match &result {
                        Value::String(s) if has('r') => s.clone(),
                        v if has('c') => v.to_string(),
                        v => serde_json::to_string_pretty(v).unwrap_or_default(),
                    };
                    out.push_str(&format!("{shown}\n"));
                }
            }
        }
        (out, String::new(), 0)
    }

    fn xargs(&mut self, args: &[String], stdin: &str) -> Ran {
        let (mut per_run, mut replace, mut at) = (usize::MAX, None, 0);
        while let Some(arg) = args.get(at) {
            match (arg.as_str(), args.get(at + 1)) {
                ("-n", Some(n)) => match n.parse::<usize>() {
                    Ok(n) if n > 0 => per_run = n,
                    _ => return fail(1, "xargs: -n needs a number"),
                },
                ("-I", Some(mark)) => replace = Some(mark.as_str()),
                _ => break,
            }
            at += 2;
        }
        let Some((name, fixed)) = args[at..].split_first() else {
            return fail(1, "xargs: a command is required");
        };
        if name == "xargs" {
            return fail(1, "xargs: cannot run xargs");
        }
        let runs: Vec<Vec<String>> = match replace {
            Some(mark) => stdin
                .lines()
                .filter(|l| !l.trim().is_empty())
                .map(|line| fixed.iter().map(|a| a.replace(mark, line.trim())).collect())
                .collect(),
            None => {
                let items: Vec<String> = stdin.split_whitespace().map(str::to_string).collect();
                let chunks = items.chunks(per_run.min(items.len().max(1)));
                chunks.map(|c| [fixed, c].concat()).collect()
            }
        };
        let (mut out, mut err, mut code) = (String::new(), String::new(), 0);
        for run in runs {
            self.xargs_runs += 1;
            if self.xargs_runs > MAX_XARGS_RUNS {
                err.push_str(&format!("xargs: more than {MAX_XARGS_RUNS} commands\n"));
                return (out, err, 1);
            }
            let (o, e, c) = self.run(name, &run, "");
            out.push_str(&o);
            err.push_str(&e);
            if c != 0 {
                code = 123;
            }
            if out.len() > MAX_STAGE {
                break;
            }
        }
        (out, err, code)
    }
}

fn tr(args: &[String], stdin: &str) -> Ran {
    let (found, sets) = flags(args, "");
    let delete = found.iter().any(|(f, _)| *f == 'd');
    let expand = |set: &str| -> Vec<char> {
        let set = set
            .replace("[:upper:]", "A-Z")
            .replace("[:lower:]", "a-z")
            .replace("[:digit:]", "0-9")
            .replace("\\n", "\n")
            .replace("\\t", "\t");
        let chars: Vec<char> = set.chars().collect();
        let (mut out, mut i) = (Vec::new(), 0);
        while i < chars.len() {
            if i + 2 < chars.len() && chars[i + 1] == '-' && chars[i] <= chars[i + 2] {
                out.extend(chars[i]..=chars[i + 2]);
                i += 3;
            } else {
                out.push(chars[i]);
                i += 1;
            }
        }
        out
    };
    let out: String = match (delete, sets.as_slice()) {
        (true, [set]) => {
            let gone = expand(set);
            stdin.chars().filter(|c| !gone.contains(c)).collect()
        }
        (false, [from, to]) => {
            let (from, to) = (expand(from), expand(to));
            let map = |c: char| {
                let at = from.iter().position(|f| *f == c);
                at.and_then(|i| to.get(i).or(to.last()))
                    .copied()
                    .unwrap_or(c)
            };
            stdin.chars().map(map).collect()
        }
        _ => return fail(1, "tr: usage: tr SET1 SET2, or tr -d SET"),
    };
    (out, String::new(), 0)
}

enum Address {
    All,
    Lines(usize, usize),
    Matching(Regex),
}

impl Address {
    fn selects(&self, number: usize, line: &str) -> bool {
        match self {
            Self::All => true,
            Self::Lines(from, to) => (*from..=*to).contains(&number),
            Self::Matching(re) => re.is_match(line),
        }
    }
}

enum Action {
    Print,
    Delete,
    Substitute(Regex, String, bool),
}

/// One `sed` command: `s/re/to/[gi]`, `p` or `d`, after an optional `N`, `N,M` or `/re/`.
struct Edit {
    address: Address,
    action: Action,
}

impl Edit {
    fn parse(script: &str) -> Result<Self, String> {
        let bad = || {
            format!(
                "unsupported script `{script}` (available: s/re/to/[gi], p, d, with N, N,M or /re/ in front)"
            )
        };
        let mut rest = script.trim();
        let mut address = Address::All;
        if let Some(after) = rest.strip_prefix('/') {
            let (re, after) = after.split_once('/').ok_or_else(bad)?;
            address = Address::Matching(Regex::new(re).map_err(|_| bad())?);
            rest = after;
        } else {
            let end = rest
                .find(|c: char| !(c.is_ascii_digit() || c == ','))
                .unwrap_or(rest.len());
            if end > 0 {
                let (from, to) = rest[..end]
                    .split_once(',')
                    .unwrap_or((&rest[..end], &rest[..end]));
                let number = |s: &str| s.parse::<usize>().map_err(|_| bad());
                address = Address::Lines(number(from)?, number(to)?);
                rest = &rest[end..];
            }
        }
        let action = match rest.trim() {
            "p" => Action::Print,
            "d" => Action::Delete,
            s if s.starts_with('s') => {
                let mut chars = s[1..].chars();
                let delimiter = chars.next().ok_or_else(bad)?;
                let parts: Vec<&str> = chars.as_str().split(delimiter).collect();
                let [re, to, options] = parts.as_slice() else {
                    return Err(bad());
                };
                if options.chars().any(|c| !matches!(c, 'g' | 'i')) {
                    return Err(bad());
                }
                let re = RegexBuilder::new(re)
                    .case_insensitive(options.contains('i'))
                    .build()
                    .map_err(|_| bad())?;
                // sed's `&` and `\1` are `${0}` and `${1}` here.
                let mut replacement = to.replace('$', "$$").replace('&', "${0}");
                for n in 1..=9 {
                    replacement = replacement.replace(&format!("\\{n}"), &format!("${{{n}}}"));
                }
                Action::Substitute(re, replacement, options.contains('g'))
            }
            _ => return Err(bad()),
        };
        Ok(Self { address, action })
    }
}

/// Cut `text` to at most `max` bytes, on a character boundary.
fn cap(text: &mut String, max: usize) -> bool {
    if text.len() <= max {
        return false;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    true
}

/// Run `command` over `fs`.
#[must_use]
pub fn run(fs: &Fs, command: &str) -> Output {
    let stages = match parse(command) {
        Ok(stages) => stages,
        Err(e) => {
            return Output {
                stderr: format!("{e}\n"),
                exit_code: 2,
                ..Output::default()
            };
        }
    };
    let mut shell = Shell { fs, xargs_runs: 0 };
    let mut out = Output::default();
    for stage in stages {
        // Unquoted patterns become the paths they match, or stay as written.
        let mut words = Vec::new();
        for (word, pattern) in stage {
            let matches: Vec<String> = match glob(&absolute(&word), false) {
                Some(re) if pattern => fs
                    .under("/")
                    .filter(|p| re.is_match(p))
                    .map(str::to_string)
                    .collect(),
                _ => Vec::new(),
            };
            if matches.is_empty() {
                words.push(word);
            } else {
                words.extend(matches);
            }
        }
        let Some((name, args)) = words.split_first() else {
            continue;
        };
        let (mut stdout, stderr, code) = shell.run(name, args, &out.stdout);
        out.truncated |= cap(&mut stdout, MAX_STAGE);
        out.stdout = stdout;
        out.stderr.push_str(&stderr);
        out.exit_code = code;
    }
    out.truncated |= cap(&mut out.stdout, MAX_OUTPUT);
    cap(&mut out.stderr, MAX_OUTPUT);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fs() -> Fs {
        let mut fs = Fs::default();
        fs.add("/library/README.md", "# Library\nTwo providers.\n".into());
        fs.add(
            "/library/dev/npm/package.md",
            "# Package details\nname: required\nFree.\n".into(),
        );
        fs.add(
            "/library/dev/npm/search.md",
            "# Search packages\nquery: required\n".into(),
        );
        fs.add(
            "/library/finance/fred/series/observations.md",
            "# Series\nseries_id\n".into(),
        );
        fs.add(
            "/examples/npm/package.json",
            "{\"provider\":\"npm\",\"options\":{\"name\":\"express\"}}".into(),
        );
        fs
    }

    fn sh(command: &str) -> (String, i32) {
        let out = run(&fs(), command);
        (out.stdout, out.exit_code)
    }

    #[test]
    fn listing_and_reading() {
        assert_eq!(sh("ls /"), ("examples/\nlibrary/\n".into(), 0));
        assert_eq!(
            sh("ls -la /library/dev/npm/"),
            ("package.md\nsearch.md\n".into(), 0)
        );
        assert_eq!(sh("ls library/../library/dev"), ("npm/\n".into(), 0));
        assert!(
            sh("ls -R /library")
                .0
                .contains("/library/finance/fred/series:\nobservations.md\n")
        );
        assert_eq!(sh("ls /nope").1, 2);
        assert_eq!(
            sh("cat /library/README.md | head -1"),
            ("# Library\n".into(), 0)
        );
        assert_eq!(
            sh("cat /library/dev/npm/*.md | grep -c required"),
            ("2\n".into(), 0)
        );
        assert_eq!(
            sh("tail -n 1 /library/dev/npm/package.md"),
            ("Free.\n".into(), 0)
        );
        assert_eq!(
            sh("head -n1 /library/README.md /library/dev/npm/search.md").0,
            "==> /library/README.md <==\n# Library\n==> /library/dev/npm/search.md <==\n# Search packages\n"
        );
        let out = run(&fs(), "cat /library /nope");
        assert_eq!(
            (out.exit_code, out.stderr.as_str()),
            (1, "cat: /library: Is a directory\n")
        );
    }

    #[test]
    fn searching() {
        assert_eq!(
            sh("grep -ril PACKAGE /library"),
            (
                "/library/dev/npm/package.md\n/library/dev/npm/search.md\n".into(),
                0
            )
        );
        assert_eq!(
            sh("grep -rn 'series_id' /library"),
            (
                "/library/finance/fred/series/observations.md:2:series_id\n".into(),
                0
            )
        );
        assert_eq!(
            sh("grep -v required /library/dev/npm/search.md"),
            ("# Search packages\n".into(), 0)
        );
        assert_eq!(sh("grep -F 'a.c' /library/README.md"), (String::new(), 1));
        assert_eq!(sh("grep '(' /library/README.md").1, 2);
        assert_eq!(sh("grep -z x /library/README.md").1, 2);
        assert_eq!(
            sh("find /library -name '*.md' -type f | wc -l"),
            ("4\n".into(), 0)
        );
        assert_eq!(
            sh("find /library -maxdepth 1 -type d"),
            ("/library\n/library/dev\n/library/finance\n".into(), 0)
        );
        assert_eq!(
            sh("find / -path '*fred*' -iname 'OBS*'"),
            ("/library/finance/fred/series/observations.md\n".into(), 0)
        );
        assert_eq!(sh("find /library -newer x").1, 1);
    }

    #[test]
    fn text_tools() {
        assert_eq!(
            sh("find /library -type f | cut -d / -f 3 | sort | uniq -c | sort -rn | head -1"),
            ("      2 dev\n".into(), 0)
        );
        assert_eq!(
            sh("ls /library/dev/npm | sed 's/\\.md$//' | tr a-z A-Z | sort -r"),
            ("SEARCH\nPACKAGE\n".into(), 0)
        );
        assert_eq!(
            sh("sed -n '2p' /library/README.md"),
            ("Two providers.\n".into(), 0)
        );
        assert_eq!(
            sh("sed '/Library/d' /library/README.md"),
            ("Two providers.\n".into(), 0)
        );
        assert_eq!(sh("sed 's/\\(Two\\) /[&]/' /library/README.md").1, 0);
        assert_eq!(
            sh("sed 's/o/0/g' /library/README.md | tail -1"),
            ("Tw0 pr0viders.\n".into(), 0)
        );
        assert_eq!(sh("sed 'y/a/b/' /library/README.md").1, 1);
        assert_eq!(
            sh("cat /library/README.md | tr -d '\\n' | wc -c"),
            ("23\n".into(), 0)
        );
        assert_eq!(
            sh("wc /library/README.md"),
            ("2 4 25 /library/README.md\n".into(), 0)
        );
        assert_eq!(
            sh("ls /library/dev/npm | cut -d . -f 2-"),
            ("md\nmd\n".into(), 0)
        );
        assert_eq!(
            sh("jq -r .options.name /examples/npm/package.json"),
            ("express\n".into(), 0)
        );
        assert_eq!(
            sh("cat /examples/npm/package.json | jq -c 'keys'"),
            ("[\"options\",\"provider\"]\n".into(), 0)
        );
        assert_eq!(sh("jq . /library/README.md").1, 2);
        assert_eq!(sh("jq 'select(.a)' /examples/npm/package.json").1, 5);
        assert_eq!(
            sh("find /library/dev -type f | xargs grep -l query"),
            ("/library/dev/npm/search.md\n".into(), 0)
        );
        assert_eq!(
            sh("ls /library/dev/npm | xargs -I {} head -1 /library/dev/npm/{}"),
            ("# Package details\n# Search packages\n".into(), 0)
        );
        assert_eq!(sh("ls /library | xargs -n 1 xargs ls").1, 1);
    }

    /// Nothing but the built-ins runs, whatever the command says.
    #[test]
    fn shell_syntax_and_other_programs_are_refused() {
        for command in [
            "ls; rm -rf /",
            "ls && id",
            "cat /library/README.md > /tmp/x",
            "cat < /etc/passwd",
            "echo `id`",
            "ls $(id)",
            "ls \"$HOME\"",
            "ls || ls",
            "ls &",
            "ls |",
            "| ls",
            "",
            "cat 'unterminated",
        ] {
            let out = run(&fs(), command);
            assert_eq!((out.exit_code, out.stdout.as_str()), (2, ""), "{command}");
        }
        for command in [
            "rm -rf /library",
            "sh -c ls",
            "curl http://x",
            "ls | xargs rm",
            "env",
        ] {
            let out = run(&fs(), command);
            assert!(
                out.stderr.contains("command not found"),
                "{command}: {}",
                out.stderr
            );
            assert_ne!(out.exit_code, 0);
        }
        // The real file system is not there.
        assert_eq!(sh("cat /etc/passwd").1, 1);
        assert_eq!(sh("cat ../../etc/passwd").1, 1);
        assert_eq!(sh("ls '/library/*'").1, 2, "a quoted pattern is a name");
    }

    #[test]
    fn output_and_work_are_bounded() {
        let mut big = fs();
        big.add("/big", "0123456789\n".repeat(10_000));
        let out = run(&big, "cat /big");
        assert!(out.truncated && out.stdout.len() == MAX_OUTPUT);
        let out = run(&big, "cat /big | wc -l");
        assert!(!out.truncated && out.stdout == "10000\n");
        // 300 names would be 300 commands.
        let out = run(&big, "cat /big | head -300 | xargs -n 1 ls");
        assert!(
            out.stderr.contains("more than 256 commands"),
            "{}",
            out.stderr
        );
        let many = vec!["cat"; MAX_STAGES + 1].join(" | ");
        assert_eq!(run(&big, &many).exit_code, 2);
    }
}
