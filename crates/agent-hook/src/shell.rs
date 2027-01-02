//! Finds the commands in a line of shell, well enough to recognise a few by name.
//!
//! This is a guardrail and not a sandbox: a command hidden in a script, a variable, a quoted
//! `"$(...)"` or `bash -c "..."` is not seen. Text that only mentions a command must not be
//! taken for one, so quotes, comments and here-documents are followed closely.
//!
//! Only some agents say that their shell is PowerShell, so the parts of it that Bash doesn't
//! have are always read.

/// Splits shell text into simple commands, each a list of words without their quotes.
pub fn commands(text: &str, is_powershell: bool) -> Vec<Vec<String>> {
    let mut parser = Parser {
        escape: if is_powershell { '`' } else { '\\' },
        rest: text,
        word: None,
        words: Vec::new(),
        commands: Vec::new(),
        documents: Vec::new(),
    };
    parser.run();
    parser.commands
}

struct Parser<'a> {
    escape: char,
    rest: &'a str,
    word: Option<String>,
    words: Vec<String>,
    commands: Vec<Vec<String>>,
    /// End markers of the here-documents that start after this line, and whether there may be
    /// tabs before them.
    documents: Vec<(String, bool)>,
}

impl Parser<'_> {
    fn run(&mut self) {
        while let Some(c) = self.rest.chars().next() {
            let started = self.word.is_some();
            if !started && self.skip_here_string() {
                continue;
            }
            self.rest = &self.rest[c.len_utf8()..];
            match c {
                '\'' => self.quoted('\''),
                '"' => self.quoted('"'),
                c if c == self.escape => self.escaped(),
                '#' if !started => self.skip_line(),
                // PowerShell's comments and line breaks. Bash has no space before a closing `.
                '<' if self.rest.starts_with('#') => {
                    self.rest = self.rest.split_once("#>").map_or("", |(_, rest)| rest);
                }
                '`' if !started && self.rest.starts_with(['\r', '\n']) => self.escaped(),
                '<' if self.rest.starts_with("<<") => self.rest = &self.rest[2..],
                '<' if self.rest.starts_with('<') => self.here_document(),
                '\n' => {
                    self.end_command();
                    self.skip_documents();
                }
                '(' if self.skip_arithmetic() => {}
                ';' | '&' | '|' | '(' | ')' | '`' => self.end_command(),
                c if c.is_whitespace() => self.end_word(),
                c => self.word.get_or_insert_with(String::new).push(c),
            }
        }
        self.end_command();
    }

    fn end_word(&mut self) {
        self.words.extend(self.word.take());
    }

    fn end_command(&mut self) {
        self.end_word();
        if !self.words.is_empty() {
            self.commands.push(std::mem::take(&mut self.words));
        }
    }

    fn quoted(&mut self, quote: char) {
        let word = self.word.get_or_insert_with(String::new);
        let mut chars = self.rest.char_indices();
        while let Some((at, c)) = chars.next() {
            match c {
                // Before anything else it is just a character, as in "C:\git\git.exe".
                c if c == self.escape
                    && quote == '"'
                    && self.rest[at + 1..].starts_with(['"', '\\', '$', '`']) =>
                {
                    word.extend(chars.next().map(|(_, c)| c));
                }
                c if c == quote => {
                    self.rest = &self.rest[at + 1..];
                    return;
                }
                c => word.push(c),
            }
        }
        self.rest = "";
    }

    fn escaped(&mut self) {
        let Some(c) = self.rest.chars().next() else {
            return;
        };
        self.rest = &self.rest[c.len_utf8()..];
        // An escaped line break joins two lines. Windows ends lines with two characters.
        match c {
            '\n' => {}
            '\r' if self.rest.starts_with('\n') => self.rest = &self.rest[1..],
            c => self.word.get_or_insert_with(String::new).push(c),
        }
    }

    fn skip_line(&mut self) {
        let end = self.rest.find('\n').unwrap_or(self.rest.len());
        self.rest = &self.rest[end..];
    }

    /// Skips `((1 << 2))`, which has no here-document in it.
    fn skip_arithmetic(&mut self) -> bool {
        let line = self.rest.lines().next().unwrap_or_default();
        let end = line.find("))").filter(|_| line.starts_with('('));
        self.rest = &self.rest[end.map_or(0, |at| at + 2)..];
        end.is_some()
    }

    /// Skips PowerShell's @'...'@ and @"..."@, which end at the start of a line.
    fn skip_here_string(&mut self) -> bool {
        for (start, end) in [("@'", "\n'@"), ("@\"", "\n\"@")] {
            let Some(rest) = self.rest.strip_prefix(start) else {
                continue;
            };
            if rest.trim_start_matches('\r').starts_with('\n') {
                self.rest = rest.find(end).map_or("", |at| &rest[at + end.len()..]);
                self.words.push(String::new());
                return true;
            }
        }
        false
    }

    /// Notes the end marker of a here-document. Its text starts on the next line.
    fn here_document(&mut self) {
        self.end_word();
        let rest = &self.rest[1..];
        let may_have_tabs = rest.starts_with('-');
        let rest = rest.trim_start_matches(['-', ' ', '\t']);
        let quote = rest.chars().next().filter(|c| matches!(c, '\'' | '"'));
        let (marker, rest) = match quote {
            Some(quote) => rest[1..].split_once(quote).unwrap_or((&rest[1..], "")),
            None => rest.split_at(
                rest.find(|c: char| c.is_whitespace() || ";&|()<>".contains(c))
                    .unwrap_or(rest.len()),
            ),
        };
        let marker = marker.trim_start_matches('\\').to_string();
        self.rest = rest;
        if !marker.is_empty() {
            self.documents.push((marker, may_have_tabs));
        }
    }

    fn skip_documents(&mut self) {
        for (marker, may_have_tabs) in std::mem::take(&mut self.documents) {
            while !self.rest.is_empty() {
                let (line, rest) = self.rest.split_once('\n').unwrap_or((self.rest, ""));
                self.rest = rest;
                let line = line.trim_end_matches('\r');
                if line == marker || (may_have_tabs && line.trim_start_matches('\t') == marker) {
                    break;
                }
            }
        }
    }
}

/// Words that run the command after them.
const WRAPPERS: [&str; 16] = [
    "!", "{", "command", "do", "elif", "else", "env", "exec", "if", "nohup", "proxy", "rtk",
    "sudo", "then", "time", "timeout",
];

/// The program a simple command runs and its arguments, without variables and wrappers.
pub fn program(words: &[String]) -> Option<(String, &[String])> {
    let mut wrapped = false;
    // PowerShell's `$out = git log`.
    let is_assignment = words[0].starts_with('$') && words.get(1).is_some_and(|word| word == "=");
    let start = if is_assignment { 2 } else { 0 };
    for (at, word) in words.iter().enumerate().skip(start) {
        let is_variable = word.split_once('=').is_some_and(|(name, _)| {
            !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        });
        // Such as `timeout -k 5 30s`.
        let is_option = word.starts_with('-') || word.starts_with(|c: char| c.is_ascii_digit());
        if is_variable || (wrapped && is_option) {
            continue;
        }
        if WRAPPERS.contains(&word.as_str()) {
            wrapped = true;
            continue;
        }
        let name = word.rsplit(['/', '\\']).next()?.to_ascii_lowercase();
        let name = name.strip_suffix(".exe").unwrap_or(&name).to_string();
        return Some((name, &words[at + 1..]));
    }
    None
}

/// The arguments from the subcommand on, without the options before it. `with_value` lists
/// the options whose value is a word of its own.
pub fn subcommand<'a>(args: &'a [String], with_value: &[&str]) -> &'a [String] {
    let mut at = 0;
    while args.get(at).is_some_and(|arg| arg.starts_with('-')) {
        at += 1 + usize::from(with_value.contains(&args[at].as_str()));
    }
    args.get(at..).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn joined(text: &str) -> Vec<String> {
        let found = commands(text, false);
        found.iter().map(|words| words.join("|")).collect()
    }

    #[test]
    fn splits_commands_and_words() {
        for (text, wanted) in [
            ("git status", &["git|status"][..]),
            (
                "a 1 && b 2 || c; d | e & f",
                &["a|1", "b|2", "c", "d", "e", "f"],
            ),
            ("a\nb\r\nc", &["a", "b", "c"]),
            ("x=$(git log) y", &["x=$", "git|log", "y"]),
            ("echo `git log`", &["echo", "git|log"]),
            ("git \\\n  log \\\r\n -1", &["git|log|-1"]),
            ("a 'b c'd \"e \\\" f\" \\;", &["a|b cd|e \" f|;"]),
            (r#""C:\a b\x" "\\ \$a \`""#, &[r"C:\a b\x|\ $a `"]),
            ("git `\n  log `\r\n -1", &["git|log|-1"]),
            ("x=`git log`\ngit status", &["x=", "git|log", "git|status"]),
            ("a <# git x\n#> b <# c", &["a|b"]),
            ("a '' b", &["a||b"]),
            ("a # git log\nb#c", &["a", "b#c"]),
            ("echo é 'ü", &["echo|é|ü"]),
            ("a \\", &["a"]),
        ] {
            assert_eq!(joined(text), wanted, "{text}");
        }
    }

    #[test]
    fn text_in_documents_is_not_a_command() {
        for (text, wanted) in [
            ("cat <<'EOF' > f\ngit x\nEOF\nb", &["cat|>|f", "b"][..]),
            ("cat <<-EOF\n\tgit x\n\tEOF\nb", &["cat", "b"]),
            ("cat <<EOF\n\tEOF\ngit x\nEOF\nb", &["cat", "b"]),
            ("a $((1 << 2)) 3\nb", &["a|$|3", "b"]),
            ("((a; b) )", &["a", "b"]),
            ("cat << \"A B\"\ngit x\nA B\nb", &["cat", "b"]),
            ("cat <<\\EOF\ngit x\nEOF\nb", &["cat", "b"]),
            ("cat <<'EOF\ngit x", &["cat"]),
            ("a <<X; b <<Y\n1\nX\n2\nY\nc", &["a", "b", "c"]),
            ("cat <<< word\nb", &["cat|word", "b"]),
            ("cat <<EOF\r\ngit x\r\nEOF\r\nb", &["cat", "b"]),
            ("a -m @'\ndon't\ngit x\n'@\nb", &["a|-m|", "b"]),
            ("a @\"\r\ngit x\r\n\"@; b", &["a|", "b"]),
            ("a @'never ends\n", &["a|@never ends\n"]),
        ] {
            assert_eq!(joined(text), wanted, "{text}");
        }
    }

    #[test]
    fn finds_the_program_behind_wrappers() {
        for (text, wanted) in [
            ("git log", Some(("git", 1))),
            ("A=1 B= git log", Some(("git", 1))),
            (
                "sudo -n timeout -k 5 30s /usr/bin/git log",
                Some(("git", 1)),
            ),
            ("rtk git log -1", Some(("git", 2))),
            ("'C:\\Program Files\\Git\\GIT.EXE'", Some(("git", 0))),
            ("echo git log", Some(("echo", 2))),
            ("2fast git", Some(("2fast", 1))),
            ("--x=1 git", Some(("--x=1", 1))),
            ("$out = rtk git log", Some(("git", 1))),
            ("$git log", Some(("$git", 1))),
            ("$a =", None),
            ("x = git", Some(("x", 2))),
            ("A=1", None),
        ] {
            let words = commands(text, false).remove(0);
            let found = program(&words).map(|(name, args)| (name, args.len()));
            assert_eq!(found, wanted.map(|(n, a)| (n.to_string(), a)), "{text}");
        }
    }

    #[test]
    fn finds_the_subcommand_behind_options() {
        for (text, wanted) in [
            ("worktree add", "worktree add"),
            ("-C dir --no-pager -c a=b worktree add x", "worktree add x"),
            ("--git-dir=x log", "log"),
            ("-C", ""),
            ("", ""),
        ] {
            let args: Vec<String> = text.split_whitespace().map(String::from).collect();
            assert_eq!(subcommand(&args, &["-C", "-c"]).join(" "), wanted, "{text}");
        }
    }
}
