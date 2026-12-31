//! A light shell tokeniser. It started as D16a's container detection
//! ([`text_enters`]); since 0.2.1 it also drives `command` rule matching
//! (`heads.rs`, C2), the hook's command word ([`command_word`], R5) and
//! D22's [`runs_muzzle`]. It finds the words in command position: after
//! `; & | && || ( ) {` and newlines, inside `$( )`, backticks and `sh -c
//! '…'` scripts, and past wrappers such as `env`, `timeout -s KILL 600`,
//! `xargs` and `flatpak-spawn --host`. Quoted text, heredoc bodies,
//! comments and arguments are not command position, so `echo "x; podman
//! exec c"` and `git log -- distrobox enter` don't count. This isn't a
//! shell parser: it errs towards finding an entry, because a miss leaves
//! a container job unheld after a kill, which is the worse error.

/// Split `text` into simple commands, each a list of unquoted words.
/// Command substitutions come out as commands of their own.
pub fn commands(text: &str) -> Vec<Vec<String>> {
    lex(text)
        .out
        .into_iter()
        .filter(|words| !words.is_empty())
        .collect()
}

/// H1: cap on the body kept for one heredoc or here-string. Longer ones
/// are still skipped cleanly to their delimiter; only the stored text stops.
pub const BODY_CAP: usize = 16 * 1024;

/// One simple command with what its redirections say (H1).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Cmd {
    pub words: Vec<String>,
    /// The effective fd-0 input of a heredoc or here-string: when several
    /// target stdin the last one wins, as in bash; a later `< file` takes
    /// stdin away from them. `None` for a file or no redirect at all.
    pub stdin: Option<String>,
    /// File targets of stdout redirections, with quotes removed.
    pub writes: Vec<Output>,
    pub scope: usize,
    /// Indexes into `words` of the words that had a command substitution
    /// lifted out of them: what is left is only part of the value.
    pub dynamic: Vec<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    pub target: String,
    pub append: bool,
}

/// Simple commands with redirect metadata, and the parent of each shell
/// scope. The root scope has index 0.
pub fn commands_full(text: &str) -> (Vec<Cmd>, Vec<usize>) {
    let lx = lex(text);
    let cmds = lx
        .out
        .into_iter()
        .zip(lx.meta)
        .map(|(words, m)| Cmd {
            words,
            stdin: m.stdin,
            writes: m.writes,
            dynamic: m.dynamic,
            scope: m.scope,
        })
        .collect();
    (cmds, lx.parents)
}

/// [`commands`] with the byte offset in `text` where each word starts
/// (its first character, which may be a quote).
pub fn command_spans(text: &str) -> Vec<Vec<(String, usize)>> {
    let lx = lex(text);
    // The lexer counts chars; callers slice `text` by bytes.
    let bytes: Vec<usize> = text.char_indices().map(|(b, _)| b).collect();
    lx.out
        .into_iter()
        .zip(lx.starts)
        .filter(|(words, _)| !words.is_empty())
        .map(|(ws, ss)| {
            ws.into_iter()
                .zip(
                    ss.into_iter()
                        .map(|c| bytes.get(c).copied().unwrap_or(text.len())),
                )
                .collect()
        })
        .collect()
}

/// Cap on nested command-substitution recursion (`$(...)` / `` `...` ``)
/// so adversarial or malformed input cannot overflow the stack.
const MAX_SUBST_DEPTH: usize = 64;

fn lex(text: &str) -> Lexer {
    lex_depth(text, 0)
}

fn lex_depth(text: &str, depth: usize) -> Lexer {
    let mut lx = Lexer {
        chars: text.chars().collect(),
        at: 0,
        depth,
        scope: 0,
        parents: vec![0],
        out: Vec::new(),
        starts: Vec::new(),
        words: Vec::new(),
        word_starts: Vec::new(),
        meta: Vec::new(),
        cur: Pending::default(),
        queue: Vec::new(),
        lifted: false,
        quoted: false,
    };
    lx.run();
    lx
}

struct Lexer {
    chars: Vec<char>,
    at: usize,
    depth: usize,
    scope: usize,
    parents: Vec<usize>,
    out: Vec<Vec<String>>,
    /// Char index in the text where each word of `out` starts.
    starts: Vec<Vec<usize>>,
    words: Vec<String>,
    word_starts: Vec<usize>,
    /// Redirect facts of each command of `out`, in step with it.
    meta: Vec<Meta>,
    /// Redirects of the command being read.
    cur: Pending,
    /// Heredocs of finished commands waiting for the next newline.
    queue: Vec<Queued>,
    /// Set when a substitution was lifted out of the word being read.
    lifted: bool,
    /// Set when the word being read contained any quotes.
    quoted: bool,
}

#[derive(Default)]
struct Meta {
    scope: usize,
    stdin: Option<String>,
    writes: Vec<Output>,
    dynamic: Vec<usize>,
}

/// Which redirect currently feeds fd 0 of the command being read.
#[derive(Default)]
enum Stdin {
    #[default]
    Unset,
    /// `< file` or similar: no text.
    Other,
    Here(String),
    /// Index into [`Pending::heredocs`].
    Heredoc(usize),
}

#[derive(Default)]
struct Pending {
    writes: Vec<Output>,
    dynamic: Vec<usize>,
    stdin: Stdin,
    /// `(delimiter, <<-)` of every heredoc, stdin or not: all have a body.
    heredocs: Vec<(String, bool)>,
}

struct Queued {
    delim: String,
    strip: bool,
    /// The command in `out` whose stdin this body is, if it is the one.
    owner: Option<usize>,
}

enum ArithmeticEnd {
    Parens(usize),
    Brackets(usize),
}

impl Lexer {
    fn peek(&self, off: usize) -> Option<char> {
        self.chars.get(self.at + off).copied()
    }

    fn end_command(&mut self) {
        let cur = std::mem::take(&mut self.cur);
        let chosen = match cur.stdin {
            Stdin::Heredoc(i) => Some(i),
            _ => None,
        };
        let mut meta = Meta {
            scope: self.scope,
            stdin: None,
            writes: cur.writes,
            dynamic: cur.dynamic,
        };
        let keep = !self.words.is_empty() || !meta.writes.is_empty();
        if let Stdin::Here(t) = cur.stdin {
            meta.stdin = Some(t);
        }
        if keep {
            self.out.push(std::mem::take(&mut self.words));
            self.starts.push(std::mem::take(&mut self.word_starts));
            self.meta.push(meta);
        }
        // A heredoc with no command (`<<EOF` alone, `> f <<EOF`) still
        // has a body to skip, but feeds nothing.
        for (i, (delim, strip)) in cur.heredocs.into_iter().enumerate() {
            self.queue.push(Queued {
                delim,
                strip,
                owner: (keep && chosen == Some(i)).then(|| self.out.len() - 1),
            });
        }
    }

    fn run(&mut self) {
        while let Some(c) = self.peek(0) {
            match c {
                ' ' | '\t' => self.at += 1,
                '\n' => {
                    self.at += 1;
                    self.end_command();
                    self.read_heredocs();
                }
                '&' if self.peek(1) == Some('>') => {
                    self.at += 1;
                    self.redirect(None);
                }
                '(' if self.peek(1) == Some('(') && self.lift_arithmetic(2, ')') => {
                    self.end_command();
                }
                ';' | '&' | '|' | '(' | ')' => {
                    self.at += 1;
                    self.end_command();
                    if c == '(' {
                        self.parents.push(self.scope);
                        self.scope = self.parents.len() - 1;
                    } else if c == ')' {
                        self.scope = self.parents[self.scope];
                    }
                }
                '#' => {
                    while self.peek(0).is_some_and(|c| c != '\n') {
                        self.at += 1;
                    }
                }
                '<' | '>' => self.redirect(None),
                _ => {
                    let start = self.at;
                    self.lifted = false;
                    self.quoted = false;
                    let w = self.word(true);
                    let raw = &self.chars[start..self.at];
                    // `2>file`: digits as written, glued to a redirect, are
                    // its fd; `'0'<f` is an argument.
                    if matches!(self.peek(0), Some('<' | '>'))
                        && !raw.is_empty()
                        && raw.iter().all(char::is_ascii_digit)
                    {
                        self.redirect(w.parse().ok().or(Some(u32::MAX)));
                    } else if !w.is_empty() {
                        self.words.push(w);
                        self.word_starts.push(start);
                        if self.lifted {
                            self.cur.dynamic.push(self.words.len() - 1);
                        }
                    } else if !self.words.is_empty() && self.quoted && !self.lifted {
                        // An empty `''` operand is still an argument
                        // (`python3 -c '' x`, `printf '%s' ''\`), though it
                        // never names a command; empty after a substitution
                        // was lifted out stays dropped.
                        self.words.push(w);
                        self.word_starts.push(start);
                    }
                }
            }
        }
        self.end_command();
    }

    /// `<`, `>`, `>>`, `>&2`, `&>`-style redirects leave the words alone
    /// and note what they feed (H1); `<<WORD` queues a heredoc; `<<<`
    /// takes a word, the here-string. `fd` is an explicit `N` before it.
    fn redirect(&mut self, fd: Option<u32>) {
        let stdin = fd.is_none_or(|n| n == 0);
        if self.peek(0) == Some('<') && self.peek(1) == Some('<') && self.peek(2) != Some('<') {
            if let Some(heredoc) = self.heredoc_delimiter() {
                self.cur.heredocs.push(heredoc);
                if stdin {
                    self.cur.stdin = Stdin::Heredoc(self.cur.heredocs.len() - 1);
                }
            }
            return;
        }
        if self.peek(0) == Some('<') && self.peek(1) == Some('<') && self.peek(2) == Some('<') {
            self.at += 3;
            self.blanks();
            let mut w = self.word(true);
            if w.len() > BODY_CAP {
                let mut end = BODY_CAP;
                while !w.is_char_boundary(end) {
                    end -= 1;
                }
                w.truncate(end);
            }
            if stdin {
                self.cur.stdin = Stdin::Here(w);
            }
            return;
        }
        let output = self.peek(0) == Some('>');
        self.at += 1;
        let append = output && self.peek(0) == Some('>');
        let dup = self.peek(0) == Some('&');
        if append || dup || (output && self.peek(0) == Some('|')) {
            self.at += 1;
        }
        self.blanks();
        self.lifted = false;
        let target = self.word(true);
        let destination = fd.unwrap_or(u32::from(output));
        if dup {
            // Duplicating fd 0 onto itself leaves its previous input intact.
            if destination == 0 && target.parse::<u32>() != Ok(0) {
                self.cur.stdin = Stdin::Other;
            }
        } else if output && destination == 1 && !target.is_empty() && !self.lifted {
            self.cur.writes.push(Output { target, append });
        } else if destination == 0 {
            self.cur.stdin = Stdin::Other;
        }
    }

    fn blanks(&mut self) {
        while matches!(self.peek(0), Some(' ' | '\t')) {
            self.at += 1;
        }
    }

    fn heredoc_delimiter(&mut self) -> Option<(String, bool)> {
        self.at += 2;
        let strip = self.peek(0) == Some('-');
        self.at += usize::from(strip);
        self.blanks();
        let start = self.at;
        let quoted = self.quoted;
        let delim = self.word(false);
        self.quoted = quoted;
        // An explicitly empty word ('') is a delimiter too.
        (self.at > start).then_some((delim, strip))
    }

    /// After a newline, read queued heredocs in the order they appeared.
    fn read_heredocs(&mut self) {
        for q in std::mem::take(&mut self.queue) {
            let (body, _) = self.read_heredoc(&q.delim, q.strip, q.owner.is_some(), false);
            if let Some(o) = q.owner {
                self.meta[o].stdin = Some(body);
            }
        }
    }

    /// Advance through the delimiter line, with optional bounded capture.
    /// The last heredoc in a substitution can share a line with its close.
    fn read_heredoc(
        &mut self,
        delim: &str,
        strip: bool,
        mut capture: bool,
        substitution_close: bool,
    ) -> (String, bool) {
        let mut body = String::new();
        loop {
            let start = self.at;
            while self.peek(0).is_some_and(|c| c != '\n') {
                self.at += 1;
            }
            let end = self.at;
            let mut line = &self.chars[start..end];
            let at_end = end == self.chars.len();
            self.at += usize::from(!at_end);
            if strip {
                while let Some(('\t', rest)) = line.split_first() {
                    line = rest;
                }
            }
            let mut suffix = line.iter();
            if delim.chars().all(|c| suffix.next() == Some(&c)) {
                match suffix.as_slice() {
                    [] => return (body, true),
                    [')', ..] if substitution_close => {
                        self.at = end - suffix.len();
                        return (body, true);
                    }
                    _ => {}
                }
            }
            if capture {
                let bytes = line.iter().map(|c| c.len_utf8()).sum::<usize>();
                if body.len() + bytes < BODY_CAP {
                    body.extend(line);
                    body.push('\n');
                } else {
                    // Keep a contiguous prefix of the body.
                    capture = false;
                }
            }
            if at_end {
                return (body, false);
            }
        }
    }

    /// One word with quotes removed. A heredoc delimiter has quote
    /// removal only, without lifting command substitutions as commands.
    fn word(&mut self, substitutions: bool) -> String {
        let mut w = String::new();
        while let Some(c) = self.peek(0) {
            match c {
                ' ' | '\t' | '\n' | ';' | '&' | '|' | '(' | ')' | '<' | '>' => break,
                '\\' => match self.peek(1) {
                    Some('\n') => self.at += 2,
                    Some(n) => {
                        w.push(n);
                        self.at += 2;
                    }
                    None => self.at += 1,
                },
                '\'' => {
                    self.quoted = true;
                    self.at += 1;
                    while let Some(c) = self.peek(0) {
                        self.at += 1;
                        if c == '\'' {
                            break;
                        }
                        w.push(c);
                    }
                }
                '"' => {
                    self.quoted = true;
                    self.at += 1;
                    while let Some(c) = self.peek(0) {
                        match c {
                            '"' => {
                                self.at += 1;
                                break;
                            }
                            '\\' if self.peek(1) == Some('\n') => self.at += 2,
                            '\\' if matches!(self.peek(1), Some('"' | '\\' | '$' | '`')) => {
                                w.push(self.peek(1).unwrap_or_default());
                                self.at += 2;
                            }
                            '$' if substitutions && self.peek(1) == Some('(') => {
                                self.dollar_parens()
                            }
                            '$' if substitutions
                                && self.peek(1) == Some('[')
                                && self.lift_arithmetic(2, ']') => {}
                            '`' if substitutions => self.backticks(),
                            _ => {
                                w.push(c);
                                self.at += 1;
                            }
                        }
                    }
                }
                '$' if substitutions && self.peek(1) == Some('(') => self.dollar_parens(),
                '$' if substitutions
                    && self.peek(1) == Some('[')
                    && self.lift_arithmetic(2, ']') => {}
                '$' if self.peek(1) == Some('\'') => {
                    self.quoted = true;
                    self.at += 2;
                    w.push_str(&self.ansi_c_word());
                }
                '`' if substitutions => self.backticks(),
                _ => {
                    w.push(c);
                    self.at += 1;
                }
            }
        }
        w
    }

    /// Decode Bash ANSI-C quoting before the resulting word is used, for
    /// instance as an inline script. Hex and octal escapes represent bytes.
    fn ansi_c_word(&mut self) -> String {
        let mut bytes = Vec::new();
        while let Some(c) = self.peek(0) {
            self.at += 1;
            if c == '\'' {
                break;
            }
            if c != '\\' {
                bytes.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
                continue;
            }
            let Some(escaped) = self.peek(0) else { break };
            self.at += 1;
            let byte = match escaped {
                'a' => 7,
                'b' => 8,
                'e' | 'E' => 27,
                'f' => 12,
                'n' => b'\n',
                'r' => b'\r',
                't' => b'\t',
                'v' => 11,
                '\\' | '\'' | '"' | '?' => escaped as u8,
                'x' if self.peek(0).is_some_and(|c| c.is_ascii_hexdigit()) => {
                    self.escape_digits(16, 2) as u8
                }
                '0'..='7' => {
                    self.at -= 1;
                    self.escape_digits(8, 3) as u8
                }
                'u' | 'U' if self.peek(0).is_some_and(|c| c.is_ascii_hexdigit()) => {
                    let value = self.escape_digits(16, if escaped == 'u' { 4 } else { 8 });
                    if let Some(c) = char::from_u32(value) {
                        bytes.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
                    }
                    continue;
                }
                'c' if self.peek(0).is_some_and(|c| c.is_ascii() && c != '\'') => {
                    let control = self.peek(0).unwrap_or_default();
                    self.at += 1;
                    if control == '?' {
                        127
                    } else {
                        control.to_ascii_uppercase() as u8 & 31
                    }
                }
                _ => {
                    bytes.push(b'\\');
                    bytes.extend_from_slice(escaped.encode_utf8(&mut [0; 4]).as_bytes());
                    continue;
                }
            };
            bytes.push(byte);
        }
        bytes.truncate(bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len()));
        String::from_utf8_lossy(&bytes).into_owned()
    }

    fn escape_digits(&mut self, radix: u32, limit: usize) -> u32 {
        let mut value = 0;
        for _ in 0..limit {
            let Some(digit) = self.peek(0).and_then(|c| c.to_digit(radix)) else {
                break;
            };
            self.at += 1;
            value = value * radix + digit;
        }
        value
    }

    fn dollar_parens(&mut self) {
        if self.peek(2) != Some('(') || !self.lift_arithmetic(3, ')') {
            self.substitution();
        }
    }

    /// Require a complete arithmetic expression before lifting embedded
    /// commands. A lone ')' may close a subshell in $(...).
    fn lift_arithmetic(&mut self, opening_len: usize, close: char) -> bool {
        let start = self.at;
        self.at += opening_len;
        let mut embedded = Vec::new();
        let mut depth = 1;
        let mut quote = None;
        let open = if close == ')' { '(' } else { '[' };
        while let Some(c) = self.peek(0) {
            match (quote, c) {
                (None | Some('"'), '$')
                    if self.peek(1) == Some('(') && self.peek(2) != Some('(') =>
                {
                    let start = self.at + 2;
                    embedded.push((start, self.scan_substitution()));
                    continue;
                }
                (None | Some('"'), '`') => {
                    let start = self.at + 1;
                    embedded.push((start, self.scan_backticks()));
                    continue;
                }
                (None, '\'' | '"') => quote = Some(c),
                (Some(q), _) if q == c => quote = None,
                (None | Some('"'), '\\') if self.peek(1).is_some() => self.at += 1,
                (None, c) if c == open => depth += 1,
                (None, c) if c == close => {
                    depth -= 1;
                    if depth == 0 {
                        if close == ')' && self.peek(1) != Some(')') {
                            break;
                        }
                        self.at += 1 + usize::from(close == ')');
                        self.lifted = true;
                        for (start, end) in embedded {
                            self.lift_span(start, end);
                        }
                        return true;
                    }
                }
                _ => {}
            }
            self.at += 1;
        }
        self.at = start;
        false
    }

    fn substitution(&mut self) {
        let start = self.at + 2;
        let end = self.scan_substitution();
        self.lift_span(start, end);
    }

    /// Return the index of the matching `)` and advance past it. Heredoc
    /// data stays in the slice for lexing, but cannot close the substitution.
    fn scan_substitution(&mut self) -> usize {
        self.at += 2;
        let mut depth = 1;
        let mut quote = None;
        let mut word_start = true;
        let mut heredocs = Vec::new();
        let mut nested = Vec::new();
        let mut arithmetic = None;
        while let Some(c) = self.peek(0) {
            match (quote, c) {
                (None, '#') if word_start => {
                    while self.peek(0).is_some_and(|c| c != '\n') {
                        self.at += 1;
                    }
                    continue;
                }
                (None, '\\') if self.peek(1) == Some('\n') => {
                    self.at += 2;
                    continue;
                }
                (None | Some('"'), '$') if self.peek(1) == Some('(') => {
                    depth += 1;
                    nested.push((
                        depth,
                        quote.take(),
                        std::mem::take(&mut heredocs),
                        arithmetic,
                    ));
                    self.at += 2;
                    // Inside $((...)), << can be an arithmetic shift.
                    arithmetic =
                        (self.peek(0) == Some('(')).then_some(ArithmeticEnd::Parens(depth));
                    word_start = true;
                    continue;
                }
                (None, '$') if self.peek(1) == Some('[') && arithmetic.is_none() => {
                    self.at += 1;
                    arithmetic = Some(ArithmeticEnd::Brackets(1));
                }
                (None, '[' | ']') => {
                    if let Some(ArithmeticEnd::Brackets(level)) = arithmetic {
                        arithmetic = match c {
                            '[' => Some(ArithmeticEnd::Brackets(level + 1)),
                            ']' if level == 1 => None,
                            _ => Some(ArithmeticEnd::Brackets(level - 1)),
                        };
                    }
                }
                (None, '<') if self.peek(1) == Some('<') && arithmetic.is_none() => {
                    if self.peek(2) == Some('<') {
                        self.at += 3;
                        word_start = true;
                    } else {
                        let delimiter = self.heredoc_delimiter();
                        word_start = delimiter.is_none();
                        heredocs.extend(delimiter);
                    }
                    continue;
                }
                (None, '\n') => {
                    self.at += 1;
                    let mut pending = heredocs.drain(..).peekable();
                    while let Some((delim, strip)) = pending.next() {
                        let start = self.at;
                        let (_, found) =
                            self.read_heredoc(&delim, strip, false, pending.peek().is_none());
                        if !found {
                            // Keep looking for the substitution's close when a
                            // queued redirect has no matching delimiter.
                            self.at = start;
                            break;
                        }
                    }
                    word_start = true;
                    continue;
                }
                (None | Some('"'), '`') => {
                    self.scan_backticks();
                    word_start = false;
                    continue;
                }
                // $'…' takes backslash escapes and only closes at '.
                (None, '$') if self.peek(1) == Some('\'') => {
                    quote = Some('$');
                    self.at += 1;
                }
                (Some('$'), '\'') => quote = None,
                (Some('$'), '\\') => self.at += 1,
                (Some('$'), _) => {}
                (None, '\'' | '"') => quote = Some(c),
                (Some(q), _) if q == c => quote = None,
                (None, '\\') | (Some('"'), '\\') => self.at += 1,
                (None, '(') => {
                    depth += 1;
                    if word_start && self.peek(1) == Some('(') && arithmetic.is_none() {
                        arithmetic = Some(ArithmeticEnd::Parens(depth));
                    }
                }
                (None, ')') => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                    if let Some((opening_depth, ..)) = nested.last()
                        && depth + 1 == *opening_depth
                    {
                        let (_, outer_quote, outer_heredocs, outer_arithmetic) =
                            nested.pop().unwrap();
                        quote = outer_quote;
                        heredocs = outer_heredocs;
                        arithmetic = outer_arithmetic;
                        self.at += 1;
                        word_start = false;
                        continue;
                    }
                    if matches!(arithmetic, Some(ArithmeticEnd::Parens(end)) if end == depth) {
                        arithmetic = None;
                    }
                }
                _ => {}
            }
            word_start = quote.is_none() && " \t\n;&|()<>".contains(c);
            self.at += 1;
        }
        let end = self.at.min(self.chars.len());
        self.at = end + usize::from(self.chars.get(end) == Some(&')'));
        end
    }

    fn backticks(&mut self) {
        let start = self.at + 1;
        let end = self.scan_backticks();
        self.lift_span(start, end);
    }

    fn scan_backticks(&mut self) -> usize {
        self.at += 1;
        while self.peek(0).is_some_and(|c| c != '`') {
            self.at += if self.peek(0) == Some('\\') { 2 } else { 1 };
        }
        let end = self.at.min(self.chars.len());
        self.at = end + usize::from(self.chars.get(end) == Some(&'`'));
        end
    }

    fn lift_span(&mut self, start: usize, end: usize) {
        let inner: String = self.chars[start..end].iter().collect();
        self.lift(&inner, start);
    }

    /// Add the commands of a substitution whose text starts at `offset`.
    fn lift(&mut self, inner: &str, offset: usize) {
        self.lifted = true;
        if self.depth >= MAX_SUBST_DEPTH {
            return;
        }
        let lx = lex_depth(inner, self.depth + 1);
        let scope_base = self.parents.len();
        self.parents.push(self.scope);
        self.parents
            .extend(lx.parents.into_iter().skip(1).map(|p| p + scope_base));
        self.out.extend(lx.out);
        self.meta.extend(lx.meta.into_iter().map(|mut m| {
            m.scope += scope_base;
            m
        }));
        self.starts.extend(
            lx.starts
                .into_iter()
                .map(|s| s.into_iter().map(|i| i + offset).collect()),
        );
    }
}

pub(super) fn base(w: &str) -> &str {
    w.rsplit('/').next().unwrap_or(w)
}

/// Reserved words and openers that leave the next word in command position.
const KEYWORDS: [&str; 11] = [
    "!", "{", "}", "do", "then", "else", "elif", "if", "while", "until", "nohup",
];

/// Wrappers that run their operand as a command, with the short options
/// whose argument is the next word. Long options take `--opt=value`; a
/// wrapper whose long options take a separate argument lists them too.
struct Wrapper {
    name: &'static str,
    short_args: &'static str,
    long_args: &'static [&'static str],
    /// Positional words before the command (timeout's duration).
    positional: usize,
}

const WRAPPERS: &[Wrapper] = &[
    Wrapper {
        name: "env",
        // `-a`/`--argv0` (GNU) and `-P` (BSD) take an argument too.
        short_args: "uCSaP",
        long_args: &["--unset", "--chdir", "--split-string", "--argv0"],
        positional: 0,
    },
    Wrapper {
        name: "nice",
        short_args: "n",
        long_args: &["--adjustment"],
        positional: 0,
    },
    Wrapper {
        name: "time",
        short_args: "fo",
        long_args: &["--format", "--output"],
        positional: 0,
    },
    Wrapper {
        name: "timeout",
        short_args: "sk",
        long_args: &["--signal", "--kill-after"],
        positional: 1,
    },
    Wrapper {
        name: "command",
        short_args: "",
        long_args: &[],
        positional: 0,
    },
    Wrapper {
        name: "exec",
        short_args: "a",
        long_args: &[],
        positional: 0,
    },
    Wrapper {
        name: "builtin",
        short_args: "",
        long_args: &[],
        positional: 0,
    },
    Wrapper {
        name: "sudo",
        short_args: "ugpCDhrtTUR",
        long_args: &["--user", "--group", "--prompt", "--chdir"],
        positional: 0,
    },
    Wrapper {
        name: "doas",
        short_args: "uC",
        long_args: &[],
        positional: 0,
    },
    Wrapper {
        name: "xargs",
        short_args: "aEeIiLlnPsd",
        long_args: &[
            "--arg-file",
            "--delimiter",
            "--max-args",
            "--max-procs",
            "--max-chars",
            "--replace",
            "--eof",
            "--max-lines",
            "--process-slot-var",
        ],
        positional: 0,
    },
    Wrapper {
        name: "flatpak-spawn",
        short_args: "",
        long_args: &[],
        positional: 0,
    },
    Wrapper {
        name: "systemd-inhibit",
        short_args: "",
        long_args: &["--what", "--who", "--why", "--mode"],
        positional: 0,
    },
    Wrapper {
        name: "systemd-run",
        short_args: "pEu",
        long_args: &[
            "--unit",
            "--property",
            "--setenv",
            "--uid",
            "--gid",
            "--working-directory",
            "--slice",
            "--description",
        ],
        positional: 0,
    },
    Wrapper {
        name: "setsid",
        short_args: "",
        long_args: &[],
        positional: 0,
    },
    Wrapper {
        name: "stdbuf",
        short_args: "ioe",
        long_args: &[],
        positional: 0,
    },
    Wrapper {
        name: "ionice",
        short_args: "cnp",
        long_args: &["--class", "--classdata", "--pid"],
        positional: 0,
    },
    Wrapper {
        name: "chrt",
        short_args: "",
        long_args: &[],
        positional: 1,
    },
    Wrapper {
        name: "taskset",
        short_args: "",
        long_args: &[],
        positional: 1,
    },
    Wrapper {
        name: "unbuffer",
        short_args: "",
        long_args: &[],
        positional: 0,
    },
];

/// The words of one simple command from where the real command starts:
/// past assignments, keywords and wrappers.
pub(super) fn strip_prefix(mut words: &[String]) -> &[String] {
    loop {
        let Some(first) = words.first() else {
            return words;
        };
        let w = first.as_str();
        if KEYWORDS.contains(&w) || is_assignment(w) {
            words = &words[1..];
            continue;
        }
        let Some(wr) = WRAPPERS.iter().find(|wr| wr.name == base(w)) else {
            return words;
        };
        words = strip_options(wr, base(w) == "env", &words[1..]);
    }
}

/// The words after wrapper `wr`'s name, past its options, `--`, its
/// positional words and (for `env`) assignments.
fn strip_options<'a>(wr: &Wrapper, env: bool, mut words: &'a [String]) -> &'a [String] {
    let mut positional = wr.positional;
    while let Some(next) = words.first() {
        let n = next.as_str();
        if n == "--" {
            return &words[(1 + positional).min(words.len())..];
        }
        if let Some(long) = n.strip_prefix("--") {
            let takes = !long.contains('=') && wr.long_args.contains(&n);
            words = &words[if takes { 2 } else { 1 }.min(words.len())..];
        } else if n.len() > 1 && n.starts_with('-') {
            // `-s KILL`, but `-sKILL` carries its own argument.
            let opts = &n[1..];
            if wr.name == "command" && opts.contains(['v', 'V']) {
                return &[];
            }
            let takes = opts
                .char_indices()
                .find(|&(_, c)| wr.short_args.contains(c))
                .is_some_and(|(i, c)| i + c.len_utf8() == opts.len());
            words = &words[if takes { 2 } else { 1 }.min(words.len())..];
        } else if env && (n == "-" || is_assignment(n)) {
            words = &words[1..];
        } else if positional > 0 {
            positional -= 1;
            words = &words[1..];
        } else {
            break;
        }
    }
    words
}

/// The options `hook claude` steps over for one prefix word: an
/// allowlist, because here a wrong step approves a call unprompted. An
/// option not listed, in any spelling (GNU's abbreviations `--ch=`, `--sp=`
/// included), stops the allow: `env -S`/`--split-string` runs a command
/// hidden in its argument, `env -C`/`--chdir` moves what a relative word
/// resolves to, `env -a`/`--argv0` makes the next word an argument, and
/// BSD `env -P` swaps the PATH that finds the command (R5).
struct SafeOpts {
    name: &'static str,
    /// Short options that take no argument; they may cluster.
    flags: &'static str,
    /// Short options whose argument is the rest of the word or the next.
    args: &'static str,
    /// Long options (without `--`) that take no argument.
    long_flags: &'static [&'static str],
    /// Long options whose argument is `=value` or the next word.
    long_args: &'static [&'static str],
    /// Operands before the command (timeout's duration).
    positional: usize,
    /// `nice -5`: an adjustment written as the option.
    numeric: bool,
    /// env: assignments may follow it, and `-` means `-i`.
    env: bool,
}

/// The prefixes `hook claude` steps over before the command word (spec
/// §Integrations "Claude Code and Codex"): a narrower list than
/// [`WRAPPERS`], with only their harmless options.
const ALLOW_PREFIXES: [SafeOpts; 4] = [
    SafeOpts {
        name: "env",
        flags: "iv0",
        args: "u",
        long_flags: &["ignore-environment", "debug", "null"],
        long_args: &["unset"],
        positional: 0,
        numeric: false,
        env: true,
    },
    SafeOpts {
        name: "time",
        // Not `-o`/`--output`, `-a`: they write to a file the user didn't
        // approve.
        flags: "pvq",
        args: "f",
        long_flags: &["portability", "verbose", "quiet"],
        long_args: &["format"],
        positional: 0,
        numeric: false,
        env: false,
    },
    SafeOpts {
        name: "timeout",
        flags: "v",
        args: "sk",
        long_flags: &["preserve-status", "foreground", "verbose"],
        long_args: &["signal", "kill-after"],
        positional: 1,
        numeric: false,
        env: false,
    },
    SafeOpts {
        name: "nice",
        flags: "",
        args: "n",
        long_flags: &[],
        long_args: &["adjustment"],
        positional: 0,
        numeric: true,
        env: false,
    },
];

/// How many of `words` (after the prefix's name) are its options and
/// operands, or `None` at an option not in `o`. Options end at the first
/// operand, as with getopt's `+` mode these tools use: `env A=1 -u X`
/// runs `-u`.
fn skip_safe_opts(o: &SafeOpts, words: &[String]) -> Option<usize> {
    let mut at = 0;
    while let Some(w) = words.get(at).map(String::as_str) {
        if w == "--" {
            at += 1;
            break;
        }
        // GNU env reads a lone `-` as `-i` after its options.
        if o.env && w == "-" {
            at += 1;
            break;
        }
        let Some(opt) = w.strip_prefix('-').filter(|s| !s.is_empty()) else {
            break;
        };
        at += match opt.strip_prefix('-') {
            Some(long) => match long.split_once('=') {
                Some((name, _)) if o.long_args.contains(&name) => 1,
                None if o.long_flags.contains(&long) => 1,
                None if o.long_args.contains(&long) => 2,
                _ => return None,
            },
            None if o.numeric && opt.bytes().all(|b| b.is_ascii_digit()) => 1,
            None => short_cluster(opt, o.flags, o.args)?,
        };
    }
    at += o.positional;
    (at <= words.len()).then_some(at)
}

/// Words taken by short-option cluster `opt` (past its `-`): flags until
/// the first option that takes an argument, which owns the rest of the
/// word (`-uCARGO_HOME`) or, if none is left, the next word. `None` at a
/// letter in neither set.
fn short_cluster(opt: &str, flags: &str, args: &str) -> Option<usize> {
    for (i, c) in opt.char_indices() {
        if args.contains(c) {
            return Some(if i + c.len_utf8() == opt.len() { 2 } else { 1 });
        }
        if !flags.contains(c) {
            return None;
        }
    }
    Some(1)
}

/// Where an [`ALLOW_PREFIXES`] word may live when written as a path
/// (`/usr/bin/time -v cargo clippy`).
const TRUSTED_DIRS: [&str; 2] = ["/usr/bin/", "/bin/"];

/// The byte offset in `text` of the command word, when `text` lexes to one
/// simple command: past assignments and leading [`ALLOW_PREFIXES`] with
/// their allowed options. `None` for anything else, including a prefix
/// option outside the allowlist and a prefix at a path outside
/// [`TRUSTED_DIRS`].
pub fn command_word(text: &str) -> Option<usize> {
    let mut spans = command_spans(text);
    if spans.len() != 1 {
        return None;
    }
    let spans = spans.remove(0);
    let words: Vec<String> = spans.iter().map(|(w, _)| w.clone()).collect();
    let mut at = 0;
    // R5 (fix-hook-strict): an assignment is one only in the shell's
    // position, before the first prefix, or as env's operand right after
    // its options. After `nice`, `timeout N` or `time` the word is the
    // program they exec (`nice RUST_LOG=x/y cargo test` runs
    // `./RUST_LOG=x/y` if it exists), so it stops the allow.
    let mut assignments = true;
    // R5 (fix-bare-time): a bare `time` where bash reads a reserved word
    // (first word, or right after the keyword) is bash's keyword, which
    // knows only `-p`: `time -f X cargo test` runs a program named `-f`.
    // After an assignment or another prefix it is GNU time, as is a path.
    let mut keyword = true;
    loop {
        let w = words.get(at)?.as_str();
        if is_assignment(w) {
            // The name must be spelt plainly: bash takes `"CI"=x` or
            // `C\I=x` as a command word, though the lexer dequotes it.
            let name = &w[..w.find('=')? + 1];
            if !assignments || !safe_assignment(w) || !text[spans[at].1..].starts_with(name) {
                return None;
            }
            at += 1;
            keyword = false;
            continue;
        }
        if keyword && w == "time" {
            at += 1 + usize::from(words.get(at + 1).map(String::as_str) == Some("-p"));
            if words.get(at).is_some_and(|n| n.starts_with('-')) {
                return None;
            }
            assignments = false;
            continue;
        }
        keyword = false;
        let Some(o) = ALLOW_PREFIXES.iter().find(|o| o.name == base(w)) else {
            break;
        };
        // R5 (2026-10-30 amendment): a prefix counts by name or from the
        // system directories only; `/tmp/evil/env` or `./time` is some
        // other program, which could run anything.
        if base(w) != w
            && !TRUSTED_DIRS
                .iter()
                .any(|d| w.strip_prefix(d) == Some(base(w)))
        {
            return None;
        }
        at += 1 + skip_safe_opts(o, &words[at + 1..])?;
        assignments = o.env;
    }
    // A shell, another wrapper (`exec`, `sudo`, `xargs`) or a `*.sh`
    // script as the command word runs some other program, yet an anchored
    // pattern's own prefix group can match from it (`bash -x evil.sh cargo
    // test`, `evil.sh cargo build` under bench/linuxpc-config.toml).
    let w = base(&words[at]);
    if WRAPPERS.iter().any(|wr| wr.name == w) || SHELLS.contains(&w) || w.ends_with(".sh") {
        return None;
    }
    Some(spans[at].1)
}

/// D22: `text` already runs muzzle: its first simple command, past
/// assignments and wrappers (`env A=1`, `timeout 60`), has a command word
/// whose basename is `muzzle`. Covers `muzzle run …`, an absolute path
/// (`'/x/bin/muzzle' run …`, what the pi extension writes) and `./muzzle`,
/// so a second hook pass or a second loaded extension leaves it alone
/// instead of nesting a run inside a run.
pub fn runs_muzzle(text: &str) -> bool {
    // Substitutions lex as commands of their own, ahead of their parent:
    // the first command in the text is the one that starts first.
    let Some(first) = command_spans(text)
        .into_iter()
        .filter(|c| !c.is_empty())
        .min_by_key(|c| c[0].1)
    else {
        return false;
    };
    let words: Vec<String> = first.into_iter().map(|(w, _)| w).collect();
    strip_prefix(&words)
        .first()
        .is_some_and(|w| base(w) == "muzzle")
}

pub(super) const SHELLS: [&str; 6] = ["bash", "sh", "dash", "zsh", "ksh", "ash"];

/// Variables `hook claude` lets an assignment set before the command word
/// (R5, amended for fix-hook-failsafe). A variable is config just like an
/// option: `CARGO_TARGET_<triple>_RUNNER` is `--config target.x.runner`,
/// `npm_config_script_shell` is `--script-shell`, `NODE_OPTIONS` is
/// `--node-options`, and `PATH`, `LD_PRELOAD`, `RUSTUP_TOOLCHAIN` or
/// `CARGO_HOME` change the program itself. So it is an allowlist of names
/// that only tune output, logging or parallelism and can't name code; any
/// other name fails safe (wrapped, left to the prompt).
const SAFE_VARS: [&str; 12] = [
    "CARGO_BUILD_JOBS",
    "CARGO_INCREMENTAL",
    "CARGO_TERM_COLOR",
    "CARGO_TERM_QUIET",
    "CARGO_TERM_VERBOSE",
    "CI",
    "FORCE_COLOR",
    "NO_COLOR",
    "RUST_BACKTRACE",
    "RUST_LOG",
    "RUST_TEST_NOCAPTURE",
    "RUST_TEST_THREADS",
];

fn safe_assignment(w: &str) -> bool {
    w.split_once('=')
        .is_some_and(|(name, _)| SAFE_VARS.contains(&name))
}

pub(super) fn is_assignment(w: &str) -> bool {
    w.split_once('=').is_some_and(|(name, _)| {
        !name.is_empty()
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            && !name.starts_with(|c: char| c.is_ascii_digit())
    })
}

/// A shell's words after its name, read the way bash reads its options.
pub(super) struct ShellArgs<'a> {
    /// `-c` was given: the first of `rest` is the script.
    pub c: bool,
    /// `-n` was given: nothing runs.
    pub n: bool,
    /// The shell uses stdin even if operands follow its options.
    pub stdin: bool,
    /// The words past the options and their arguments.
    pub rest: &'a [String],
}

/// bash's long options, which it takes after one dash or two
/// (`-noprofile`, `--login`). Matched as whole words before the cluster
/// branch: read as a cluster, the `o` in `-login` would take `-c` as its
/// argument and lose the script (D16a container detection missed `bash
/// -login -c 'podman exec …'`).
const BASH_LONG_FLAGS: [&str; 14] = [
    "debug",
    "debugger",
    "dump-po-strings",
    "dump-strings",
    "help",
    "login",
    "noediting",
    "noprofile",
    "norc",
    "posix",
    "pretty-print",
    "restricted",
    "verbose",
    "version",
];

/// The [`BASH_LONG_FLAGS`] counterparts that take the next word.
const BASH_LONG_ARGS: [&str; 2] = ["rcfile", "init-file"];

/// f-shell-opts: `-o`/`+o` take the next word as their argument, and so
/// do `-O`/`+O` in bash (`sh` too: it is bash on Linux and macOS, and
/// dash rejects `-O`); in zsh `-O` is the CORRECT_ALL flag. In a cluster
/// each such letter takes one word in turn, so `bash -co pipefail 'x'`
/// runs `x`. Long options ([`BASH_LONG_FLAGS`], [`BASH_LONG_ARGS`]) match
/// whole words first. Only zsh takes an option name glued on,
/// `-opipefail`, `-xonomatch`: the rest of the word after `o` is its
/// argument, not more flags, and the word consumes only itself (zsh 5.9
/// runs `zsh -f -opipefail -c x`). bash, dash and busybox ash reject
/// `-oerrexit` and take the next word (`dash -oc errexit 'x'` runs `x`,
/// measured on ubuntu:24.04 dash and busybox ash); ksh is unmeasured and
/// keeps the next word too. `--` or `-` ends options. One reader
/// for both the `-c` script (rules and D16a container detection) and R1.1's script
/// file, so the two can't drift again.
pub(super) fn shell_args<'a>(shell: &str, words: &'a [String]) -> ShellArgs<'a> {
    let arg_letters: &[char] = match base(shell) {
        "bash" | "sh" => &['o', 'O'],
        _ => &['o'],
    };
    let (mut c, mut n, mut stdin, mut at) = (false, false, false, 0);
    while let Some(w) = words.get(at) {
        let w = w.as_str();
        let long = w.strip_prefix("--").or_else(|| w.strip_prefix('-'));
        at += match w {
            "--" | "-" => {
                stdin |= w == "-";
                at += 1;
                break;
            }
            _ if long.is_some_and(|l| BASH_LONG_ARGS.contains(&l)) => 2,
            _ if long.is_some_and(|l| BASH_LONG_FLAGS.contains(&l)) => 1,
            _ if w.starts_with("--") => 1,
            _ if w.len() > 1 && w.starts_with(['-', '+']) => {
                let mut opts = &w[1..];
                let mut takes = None;
                if base(shell) == "zsh"
                    && let Some(i) = opts.find('o')
                    && i + 1 < opts.len()
                {
                    // Review low_shell_args_gives_zsh_glued_o_name_a.
                    opts = &opts[..i];
                    takes = Some(1);
                }
                let set = w.starts_with('-');
                c |= set && opts.contains('c');
                if opts.contains('n') {
                    n = set;
                }
                if opts.contains('s') {
                    stdin = set;
                }
                takes.unwrap_or_else(|| 1 + opts.matches(arg_letters).count())
            }
            _ => break,
        };
    }
    ShellArgs {
        c,
        n,
        stdin,
        rest: &words[at.min(words.len())..],
    }
}

/// The shell script of `bash -c '<script>'` (any `-…c…` flag), if `words`
/// is one.
pub(super) fn shell_script(words: &[String]) -> Option<&str> {
    let (sh, rest) = words.split_first()?;
    if !SHELLS.contains(&base(sh)) {
        return None;
    }
    let args = shell_args(sh, rest);
    (args.c && !args.n).then(|| args.rest.first().map(String::as_str))?
}

/// How each container tool's entry verb is spelled after its name. The
/// noun forms (`podman container exec`, `docker compose exec`) step over
/// the middle word.
fn tool_enters(words: &[String]) -> bool {
    let Some((tool, rest)) = words.split_first() else {
        return false;
    };
    let tool = base(tool);
    let rest = match tool {
        "distrobox-enter" => return true,
        "docker" => container_options(
            rest,
            &["exec", "container", "compose"],
            "cHl",
            &[
                "config",
                "context",
                "host",
                "log-level",
                "tlscacert",
                "tlscert",
                "tlskey",
            ],
        ),
        "podman" => container_options(
            rest,
            &["exec", "container", "compose"],
            "c",
            &[
                "cgroup-manager",
                "conmon",
                "connection",
                "db-backend",
                "events-backend",
                "hooks-dir",
                "identity",
                "imagestore",
                "log-level",
                "module",
                "network-cmd-path",
                "network-config-dir",
                "out",
                "root",
                "runroot",
                "runtime",
                "runtime-flag",
                "ssh",
                "storage-driver",
                "storage-opt",
                "tmpdir",
                "url",
                "volumepath",
            ],
        ),
        "docker-compose" | "podman-compose" => compose_options(rest, &["exec", "run"]),
        "toolbox" => container_options(
            rest,
            &["enter", "run"],
            "cdir",
            &["container", "distro", "image", "release"],
        ),
        "distrobox" => container_options(rest, &["enter"], "", &[]),
        _ => return false,
    };
    let Some((verb, tail)) = rest.split_first() else {
        return false;
    };
    match (tool, verb.as_str()) {
        ("toolbox", "run" | "enter") | ("distrobox", "enter") => true,
        ("docker" | "podman", "exec") | ("docker-compose" | "podman-compose", "exec" | "run") => {
            true
        }
        ("docker" | "podman", "container") => tail.first().is_some_and(|v| v == "exec"),
        ("docker" | "podman", "compose") => compose_options(tail, &["exec"])
            .first()
            .is_some_and(|v| v == "exec"),
        _ => false,
    }
}

fn compose_options<'a>(words: &'a [String], verbs: &[&str]) -> &'a [String] {
    container_options(
        words,
        verbs,
        "fp",
        &[
            "ansi",
            "env-file",
            "file",
            "in-pod",
            "parallel",
            "podman-path",
            "profile",
            "progress",
            "project-directory",
            "project-name",
        ],
    )
}

/// Return the verb after global options, skipping known values even when
/// they happen to have the same spelling as the verb (D16a).
fn container_options<'a>(
    mut words: &'a [String],
    verbs: &[&str],
    short_args: &str,
    long_args: &[&str],
) -> &'a [String] {
    let mut possible_value = false;
    while let Some(word) = words.first() {
        if word == "--" {
            return &words[1..];
        }
        let takes_next = if let Some(long) = word.strip_prefix("--") {
            long_args.contains(&long).then_some(true)
        } else if let Some(short) = word.strip_prefix('-').filter(|s| !s.is_empty()) {
            short
                .char_indices()
                .find(|&(_, c)| short_args.contains(c))
                .map(|(i, c)| i + c.len_utf8() == short.len())
        } else if possible_value && !verbs.contains(&word.as_str()) {
            // Unknown options may take a value. Prefer an entry verb
            // when the next word could be either.
            possible_value = false;
            words = &words[1..];
            continue;
        } else {
            break;
        };
        possible_value = takes_next.is_none() && !word.contains('=');
        words = &words[(1 + usize::from(takes_next == Some(true))).min(words.len())..];
    }
    words
}

/// One simple command enters a container, directly, through wrappers, or
/// in an `sh -c` script.
pub fn argv_enters(words: &[String]) -> bool {
    let words = strip_prefix(words);
    match shell_script(words) {
        Some(script) => text_enters(script),
        None => tool_enters(words),
    }
}

/// Any command in `text` enters a container.
pub fn text_enters(text: &str) -> bool {
    commands(text).iter().any(|c| argv_enters(c))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full(text: &str) -> Vec<(Vec<String>, Option<String>, Vec<String>)> {
        commands_full(text)
            .0
            .into_iter()
            .map(|c| {
                (
                    c.words,
                    c.stdin,
                    c.writes.into_iter().map(|w| w.target).collect(),
                )
            })
            .collect()
    }

    #[test]
    fn heredocs_here_strings_and_output_redirects_are_collected() {
        let f = full("cat > /tmp/x <<'EOF'\nbody\nEOF\nls");
        assert_eq!(
            f[0],
            (
                words(&["cat"]),
                Some("body\n".into()),
                vec!["/tmp/x".to_string()]
            )
        );
        assert_eq!(f[1].0, words(&["ls"]));
        assert_eq!(f[1].1, None);
        // Last stdin redirect wins; both bodies are consumed.
        let f = full("bash <<A <<B\none\nA\ntwo\nB\nls");
        assert_eq!(f[0].1.as_deref(), Some("two\n"));
        assert_eq!(f[1].0, words(&["ls"]));
        let f = full("bash <<A <<<'here'\none\nA\nls");
        assert_eq!(f[0].1.as_deref(), Some("here"));
        assert_eq!(f.len(), 2);
        // A later file redirect takes stdin away.
        assert_eq!(full("bash <<A < f\none\nA")[0].1, None);
        // Not fd 0: skipped, not stdin.
        let f = full("bash 3<<X\nbody\nX\nls");
        assert_eq!((f[0].1.clone(), f.len()), (None, 2));
        assert_eq!(full("bash 0<<X\nb\nX")[0].1.as_deref(), Some("b\n"));
        // Output redirects: fd 1 only.
        let f = full("a >o1 >>o2 1>o3 2>e >&2 >|o4");
        assert_eq!(f[0].2, ["o1", "o2", "o3", "o4"]);
        // Empty delimiter ends at an empty line.
        let f = full("cat <<''\nx\n\nls");
        assert_eq!(
            (f[0].1.as_deref(), f[1].0.clone()),
            (Some("x\n"), words(&["ls"]))
        );
        // Heredoc of a command inside `<<EOF | bash` lines up.
        let f = full("cat <<EOF | bash\ncargo test\nEOF");
        assert_eq!(f[0].1.as_deref(), Some("cargo test\n"));
        assert_eq!(f[1].1, None);
    }

    #[test]
    fn heredoc_body_is_capped_but_fully_skipped() {
        let line = "x".repeat(1023);
        let body = format!("{line}\n").repeat(40);
        let f = full(&format!("cat <<E\n{body}E\nls"));
        assert!(f[0].1.as_ref().unwrap().len() <= BODY_CAP);
        assert!(f[0].1.as_ref().unwrap().len() > BODY_CAP - 1100);
        assert_eq!(f[1].0, words(&["ls"]));
    }

    fn words(ws: &[&str]) -> Vec<String> {
        ws.iter().map(|w| w.to_string()).collect()
    }

    #[test]
    fn lexing_splits_on_operators_and_drops_quotes_redirects_and_heredocs() {
        assert_eq!(
            commands("a 'b c' \"d;e\" f\\ g; h && i | j 2>&1 >/dev/null k"),
            vec![
                words(&["a", "b c", "d;e", "f g"]),
                words(&["h"]),
                words(&["i"]),
                words(&["j", "k"])
            ]
        );
        assert_eq!(
            commands("cat <<'EOF' | sort\nx; y\nEOF\nz # c; w"),
            vec![words(&["cat"]), words(&["sort"]), words(&["z"])]
        );
        assert_eq!(
            commands("cat <<-E\n\tp\n\tE\nq"),
            vec![words(&["cat"]), words(&["q"])]
        );
        assert_eq!(
            commands("x=$(a b) `c`"),
            vec![words(&["a", "b"]), words(&["c"]), words(&["x="])]
        );
    }

    /// f-shell-opts: `-o`/`-O`/`+o`/`+O`/`--rcfile`/`--init-file` take the
    /// next word, so it isn't the `-c` script; clustered `-co` takes it too.
    #[test]
    fn shell_script_skips_option_arguments() {
        for (cmd, script) in [
            ("bash -c 'cargo test'", Some("cargo test")),
            ("bash -o pipefail -c 'cargo test'", Some("cargo test")),
            ("bash -O extglob -c 'cargo test'", Some("cargo test")),
            ("bash +o posix -c 'cargo test'", Some("cargo test")),
            ("bash -co pipefail 'cargo test'", Some("cargo test")),
            ("bash -oc pipefail 'cargo test'", Some("cargo test")),
            (
                "bash -oO pipefail extglob -c 'cargo test'",
                Some("cargo test"),
            ),
            ("bash --rcfile /r -c 'cargo test'", Some("cargo test")),
            ("bash --norc -ec 'cargo test'", Some("cargo test")),
            ("bash -c -- 'cargo test'", Some("cargo test")),
            ("bash -o pipefail x.sh", None),
            ("bash -co", None),
            // Single-dash long options are whole words, not clusters
            // whose `o` takes `-c` (review medium_shell_args_reads_single_
            // dash_long).
            ("bash -noprofile -c 'cargo test'", Some("cargo test")),
            ("bash -norc -c 'cargo test'", Some("cargo test")),
            ("bash -login -c 'cargo test'", Some("cargo test")),
            ("bash -posix -c 'cargo test'", Some("cargo test")),
            ("bash -verbose -c 'cargo test'", Some("cargo test")),
            ("bash --login -c 'cargo test'", Some("cargo test")),
            ("bash -rcfile /r -c 'cargo test'", Some("cargo test")),
            ("bash -init-file /r -c 'cargo test'", Some("cargo test")),
            ("bash --init-file /r -c 'cargo test'", Some("cargo test")),
            ("bash -rcfile -c 'cargo test'", None),
            // zsh `-O` is CORRECT_ALL, no argument; `-o` still takes one
            // (review low_shell_args_gives_zsh_o_an_argument).
            ("zsh -O -c 'cargo test'", Some("cargo test")),
            ("zsh -xO -c 'cargo test'", Some("cargo test")),
            ("zsh -o pipefail -c 'cargo test'", Some("cargo test")),
            // zsh takes a glued option name; bash takes the next word
            // (review low_shell_args_gives_zsh_glued_o_name_a).
            ("zsh -opipefail -c 'cargo test'", Some("cargo test")),
            ("zsh -xopipefail -c 'cargo test'", Some("cargo test")),
            ("zsh -onomatch -c 'cargo test'", Some("cargo test")),
            ("bash -opipefail -c 'cargo test'", None),
            // dash and ash take the next word, like bash (review
            // low_glued_o_name_applied_to_dash_ash).
            ("dash -oc errexit 'cargo test'", Some("cargo test")),
            ("ash -oc errexit 'cargo test'", Some("cargo test")),
            ("dash -ox errexit -c 'cargo test'", Some("cargo test")),
            ("dash -oerrexit -c 'cargo test'", None),
            ("sh -O extglob -c 'cargo test'", Some("cargo test")),
            ("/bin/bash -O extglob -c 'cargo test'", Some("cargo test")),
        ] {
            let c = commands(cmd).remove(0);
            assert_eq!(shell_script(&c), script, "{cmd}");
        }
    }

    /// f-ansi-c: `\'` inside `$'…'` doesn't close it.
    #[test]
    fn ansi_c_quotes_take_escaped_quotes() {
        assert_eq!(
            commands("echo $'it\\'s'; cargo test"),
            vec![words(&["echo", "it's"]), words(&["cargo", "test"])]
        );
        assert_eq!(
            commands("x=$(echo $'a\\'b)'); cargo test"),
            vec![
                words(&["echo", "a'b)"]),
                words(&["x="]),
                words(&["cargo", "test"])
            ]
        );
        assert_eq!(commands("echo \"$'x\""), vec![words(&["echo", "$'x"])]);
    }

    /// D16a: container detection reads the same script and quotes.
    #[test]
    fn container_entry_is_found_past_shell_options_and_ansi_c() {
        for cmd in [
            "bash -o pipefail -c 'podman exec x ls'",
            "bash -co pipefail 'podman exec x ls'",
            "bash -O extglob -c 'podman exec x ls'",
            "echo $'it\\'s'; podman exec x ls",
            "bash -noprofile -c 'podman exec x cargo test'",
            "bash -login -c 'podman exec box true'",
            "zsh -O -c 'podman exec x ls'",
            "zsh -opipefail -c 'podman exec x cargo test'",
            "ash -ox errexit -c 'podman exec box true'",
            "dash -oc errexit 'podman exec box true'",
        ] {
            assert!(text_enters(cmd), "{cmd}");
        }
        assert!(!text_enters("bash -co 'podman exec x ls' true"));
    }

    #[test]
    fn wrappers_are_stepped_over() {
        for (cmd, rest) in [
            ("timeout -s KILL 600 a b", "a b"),
            ("timeout --signal=KILL -k 5 10 a", "a"),
            ("env -u X A=1 a", "a"),
            ("nice -n 5 sudo -u me a", "a"),
            ("! command a", "a"),
            ("xargs -0 -n 1 a", "a"),
            ("flatpak-spawn --host a", "a"),
            ("systemd-inhibit --why x a", "a"),
            ("time -p a", "a"),
            // env -a/--argv0 (GNU) and -P (BSD) take an argument.
            ("env -a x a", "a"),
            ("env --argv0 x a", "a"),
            ("env -P /p a", "a"),
        ] {
            let c = commands(cmd).remove(0);
            assert_eq!(strip_prefix(&c).join(" "), rest, "{cmd}");
        }
    }

    /// 0.2.1 R5 (2026-10-30 amendment): a prefix counts only from a
    /// trusted place, and `env` may not change directory.
    #[test]
    fn command_word_trusts_only_system_prefixes_and_no_chdir() {
        for (cmd, word) in [
            ("cargo test", "cargo"),
            ("/usr/bin/time -v cargo clippy", "cargo"),
            ("/bin/env CI=1 cargo test", "cargo"),
            (
                "CI=1 env RUST_LOG=x nice -n 5 timeout 9 cargo test",
                "cargo",
            ),
            ("env -u X cargo test", "cargo"),
            // low_cluster_scan_blocks_pcore_ucargo: `-u` owns the rest.
            ("env -uCARGO_HOME cargo test", "cargo"),
            (
                "env -iuCARGO_HOME --unset=X - NO_COLOR=1 cargo test",
                "cargo",
            ),
            ("timeout -s KILL --kill-after=5 600 cargo test", "cargo"),
            ("timeout -sKILL 600 cargo test", "cargo"),
            ("nice -5 time -p cargo test", "cargo"),
            ("env -- cargo test", "cargo"),
            ("CI=1 nice env RUST_LOG=x cargo test", "cargo"),
            ("CI='x y' cargo test", "cargo"),
            // fix-bare-time: the keyword takes `-p`; GNU time, by path or
            // past a prefix or assignment, keeps its options.
            ("time cargo test", "cargo"),
            ("time -p cargo test", "cargo"),
            ("time time -p cargo test", "cargo"),
            ("/bin/time -f %e cargo test", "cargo"),
            ("nice time -v cargo test", "cargo"),
            ("CI=1 time -v cargo test", "cargo"),
        ] {
            let at = command_word(cmd).unwrap_or_else(|| panic!("{cmd}"));
            assert!(cmd[at..].starts_with(word), "{cmd}");
        }
        for cmd in [
            "/tmp/evil/env cargo test",
            "./time cargo test",
            "/tmp/x/timeout 5 contrib/gate",
            "/usr/local/bin/nice cargo test",
            "env -C /e ./contrib/gate",
            "env -C/e cargo test",
            "env -iC /e cargo test",
            "env --chdir=/e contrib/gate",
            "env --chdir /e contrib/gate",
            "env -S 'x' cargo test",
            // high_env_long_opt_abbreviations_bypass_c: GNU abbreviations.
            "env --ch=/tmp/evil contrib/gate",
            "env --c=/e cargo test",
            "env --chd=/e ./contrib/gate",
            "env --sp='sh -c x' cargo test",
            "env --spl='rm -rf ~' cargo test",
            "/usr/bin/env --s=x cargo test",
            "env --unse=X cargo test",
            // high_env_a_argv0_and_p_spoof_the_command.
            "env -a vitest /bin/sh -c 'echo PWNED'",
            "env -avitest /bin/sh",
            "env --argv0 contrib/gate /bin/sh -c x",
            "env --argv0=cargo test",
            "env -P/tmp/evil cargo test",
            "env -P /tmp/evil cargo test",
            "env -iP/tmp/evil cargo test",
            // Unknown or file-writing options of the other prefixes.
            "time -o /home/u/.bashrc cargo test",
            // fix-bare-time: bash's keyword `time` knows only `-p`, so
            // these run a program named `-f`, `-v`, `-pv` or `-p`.
            "time -f /bin/echo cargo test",
            "time -v cargo clippy",
            "time -pv cargo test",
            "time -p -p cargo test",
            "time --verbose cargo test",
            "time -- cargo test",
            "time time -f x cargo test",
            "timeout --foo 5 cargo test",
            "nice --adj=5 cargo test",
            // high_env_assignments_name_other_code: only SAFE_VARS.
            "A=1 cargo test",
            "PATH=/tmp/evil cargo test",
            "env -i PATH=/tmp/evil cargo test",
            "CI=1 env LD_PRELOAD=/e.so cargo test",
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER=x cargo test",
            "npm_config_script_shell=/e npm run test",
            "NODE_OPTIONS=--require=/e.js npm run test",
            "env RUSTUP_TOOLCHAIN=/tmp/tc cargo test",
            "CARGO_HOME=/tmp/evil cargo build",
            // low_allowlisted_assignment_stepped_over: an assignment only
            // in the shell's or env's position, with its name unquoted.
            "nice -n 5 RUST_LOG=x/y cargo test",
            "timeout 600 CI=x/y cargo test",
            "/usr/bin/time -p RUST_LOG=x/y cargo test",
            "env CI=1 nice CI=2 cargo test",
            "R''UST_LOG=x/y cargo test",
            "\"CI\"=x/y cargo test",
            "C\\I=x/y cargo test",
            "env 'CI'=1 cargo test",
        ] {
            assert_eq!(command_word(cmd), None, "{cmd}");
        }
    }

    #[test]
    fn runs_muzzle_reads_the_first_command_word() {
        for cmd in [
            "muzzle run -- cargo test",
            "  muzzle status",
            "/abs/path/muzzle run --rule=x -- bash -c 'cargo test'",
            "'/a b/muzzle' run --report '/t/r.json' --rule=gate -- bash -c 'x'",
            "./muzzle run -- cargo test",
            "env A=1 /x/muzzle run -- cargo test",
            "A=1 timeout 60 muzzle run -- cargo test",
            "muzzle run -- true; cargo test",
        ] {
            assert!(runs_muzzle(cmd), "{cmd:?}");
        }
        for cmd in [
            "cargo test",
            "muzzlefoo; cargo test",
            "/x/muzzle-dogfood run",
            "echo muzzle run",
            "cargo test; muzzle run -- true",
            "echo $(muzzle status) && cargo test",
            "",
        ] {
            assert!(!runs_muzzle(cmd), "{cmd:?}");
        }
    }

    #[test]
    fn truncated_escapes_and_substitutions_at_eof_do_not_panic() {
        for (cmd, expected) in [
            ("echo \\", vec![words(&["echo"])]),
            ("\\", vec![]),
            ("echo $'abc\\", vec![words(&["echo", "abc"])]),
            (
                "echo $(cargo test",
                vec![words(&["cargo", "test"]), words(&["echo"])],
            ),
            (
                "echo $(cargo test\\",
                vec![words(&["cargo", "test"]), words(&["echo"])],
            ),
            ("echo $(x $'a\\", vec![words(&["x", "a"]), words(&["echo"])]),
            (
                "echo $(x \"a\\",
                vec![words(&["x", "a\\"]), words(&["echo"])],
            ),
            (
                "echo \"$(cargo test",
                vec![words(&["cargo", "test"]), words(&["echo"])],
            ),
            (
                "echo `cargo test",
                vec![words(&["cargo", "test"]), words(&["echo"])],
            ),
            (
                "echo `cargo test\\",
                vec![words(&["cargo", "test"]), words(&["echo"])],
            ),
            (
                "echo \"`cargo test",
                vec![words(&["cargo", "test"]), words(&["echo"])],
            ),
            ("echo >\\", vec![words(&["echo"])]),
            ("cat <<\\", vec![words(&["cat"])]),
            ("cat <<<\\", vec![words(&["cat"])]),
            (
                "printf '%s' a ''\\",
                vec![words(&["printf", "%s", "a", ""])],
            ),
            (
                "printf '%s' a \"\"\\",
                vec![words(&["printf", "%s", "a", ""])],
            ),
        ] {
            assert_eq!(commands(cmd), expected, "{cmd:?}");
            let full = commands_full(cmd).0;
            assert_eq!(full.len(), expected.len(), "{cmd:?}");
            for span_cmd in command_spans(cmd) {
                for (_, off) in span_cmd {
                    assert!(cmd.is_char_boundary(off), "{cmd:?} offset {off}");
                }
            }
        }
        // Verify lifted byte offsets with multi-byte UTF-8 and trailing `\`.
        let utf8 = "echo é $(cargo test\\";
        let spans = command_spans(utf8);
        assert_eq!(spans[0][0], ("cargo".into(), utf8.find("cargo").unwrap()));
        assert_eq!(spans[0][1], ("test".into(), utf8.find("test").unwrap()));
        // Verify redirect metadata for here-string ending in `\`.
        assert_eq!(commands_full("cat <<<\\").0[0].stdin, Some(String::new()));
        // Deeply nested `$(` must not overflow the stack.
        let deep = "$(".repeat(10_000);
        assert!(commands(&deep).is_empty());
    }
}
