//! A small lexer for R code at the prompt: which strings, comments, special
//! operators and brackets are still open at the end of a piece of text.
//! Completion and the signature line both build on it, so they agree on what R
//! code looks like.

/// Whether `c` can be part of an R name (`is.na`, `my_var`, `x2`).
pub fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '.' || c == '_'
}

/// Start of the R identifier ending at `pos`.
pub fn word_start(text: &str, pos: usize) -> usize {
    text[..pos].char_indices().rev().take_while(|&(_, c)| is_ident(c)).last().map_or(pos, |(i, _)| i)
}

/// A string, or a backtick-quoted name, that is still open.
#[derive(Debug, PartialEq)]
pub enum Quote {
    /// `"..."`, `'...'` or `` `...` ``, where `\` escapes the next character.
    Plain(char),
    /// A raw string such as `r"(...)"` or `R'--[...]--'`, which ends only at
    /// `close` (here `)"` and `]--'`) and has no escapes.
    Raw { close: String },
}

impl Quote {
    /// The text that would end it.
    pub fn close(&self) -> String {
        match self {
            Quote::Plain(q) => q.to_string(),
            Quote::Raw { close } => close.clone(),
        }
    }

    /// A string (as opposed to a backtick-quoted name).
    pub fn is_string(&self) -> bool {
        !matches!(self, Quote::Plain('`'))
    }
}

/// A bracket that is still open.
#[derive(Debug, PartialEq)]
pub struct Bracket {
    /// `(`, `[` or `{`.
    pub open: char,
    /// Its byte offset.
    pub at: usize,
    /// The commas directly inside it so far: which argument the end is in.
    pub commas: usize,
    /// Byte offset where the current argument starts.
    pub arg_start: usize,
}

impl Bracket {
    pub fn close(&self) -> char {
        match self.open {
            '(' => ')',
            '[' => ']',
            _ => '}',
        }
    }
}

/// What is still open at the end of the scanned text.
#[derive(Debug, Default, PartialEq)]
pub struct Scan {
    /// Open brackets, outermost first.
    pub brackets: Vec<Bracket>,
    pub quote: Option<Quote>,
    /// The text ends in a `#` comment.
    pub comment: bool,
    /// The text ends inside a special operator (`%in%`) that has no closing
    /// `%` yet.
    pub operator: bool,
}

/// Scans `text`. A closing bracket closes the innermost open bracket only if
/// it matches it; a stray one is ignored.
pub fn scan(text: &str) -> Scan {
    let mut state = Scan::default();
    let mut chars = text.char_indices();
    // The character before the current one, outside strings and comments.
    let mut prev: Option<char> = None;
    let mut before_prev: Option<char> = None;
    while let Some((i, c)) = chars.next() {
        if state.comment {
            state.comment = c != '\n';
            continue;
        }
        if state.operator {
            // Anything else up to the closing `%` is part of the name: no
            // quotes, escapes, comments or brackets. R allows no newline
            // there, so one ends an unfinished operator.
            state.operator = !matches!(c, '%' | '\n');
            continue;
        }
        match &state.quote {
            Some(Quote::Plain(q)) => {
                if c == '\\' {
                    chars.next();
                } else if c == *q {
                    state.quote = None;
                }
                continue;
            },
            Some(Quote::Raw { close }) => {
                if text[i..].starts_with(close.as_str()) {
                    // Skip the rest of the closing sequence.
                    for _ in 1..close.chars().count() {
                        chars.next();
                    }
                    state.quote = None;
                }
                continue;
            },
            None => {},
        }
        match c {
            '"' | '\'' => {
                let raw_prefix = matches!(prev, Some('r' | 'R')) && !before_prev.is_some_and(is_ident);
                state.quote = Some(raw_prefix.then(|| raw_close(&text[i + 1..], c)).flatten().unwrap_or(Quote::Plain(c)));
            },
            '`' => state.quote = Some(Quote::Plain(c)),
            '#' => state.comment = true,
            '%' => state.operator = true,
            '(' | '[' | '{' => state.brackets.push(Bracket { open: c, at: i, commas: 0, arg_start: i + 1 }),
            ')' | ']' | '}' => {
                if state.brackets.last().is_some_and(|b| b.close() == c) {
                    state.brackets.pop();
                }
            },
            ',' => {
                if let Some(top) = state.brackets.last_mut() {
                    top.commas += 1;
                    top.arg_start = i + 1;
                }
            },
            _ => {},
        }
        before_prev = prev;
        prev = Some(c);
    }
    state
}

/// After `r"`, the dashes and bracket that open a raw string, as the
/// `Quote::Raw` they start; `None` if `rest` doesn't start one.
fn raw_close(rest: &str, quote: char) -> Option<Quote> {
    let dashes = rest.chars().take_while(|&c| c == '-').count();
    let close = match rest[dashes..].chars().next()? {
        '(' => ')',
        '[' => ']',
        '{' => '}',
        _ => return None,
    };
    Some(Quote::Raw { close: format!("{close}{}{quote}", "-".repeat(dashes)) })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(text: &str) -> String {
        scan(text).brackets.iter().map(|b| b.open).collect()
    }

    #[test]
    fn dotted_identifiers_are_one_word() {
        assert_eq!(word_start("x <- is.na", 10), 5);
        assert_eq!(word_start("f(", 2), 2);
    }

    #[test]
    fn brackets_in_strings_and_comments_do_not_count() {
        assert_eq!(open("f(\"(\", '[', `{`"), "(");
        assert_eq!(open("f(x) # (\ng("), "(");
        assert_eq!(open("f(\"a\\\"(\""), "(");
    }

    #[test]
    fn only_a_matching_bracket_closes() {
        assert_eq!(open("f(x[1]"), "(");
        assert_eq!(open("f(x]"), "(");
        assert_eq!(open("{f(x)}"), "");
    }

    #[test]
    fn raw_strings_end_only_at_their_closing_sequence() {
        let s = scan("f(r\"(a\\\"b)\", ");
        assert_eq!((s.quote, open("f(r\"(a\\\"b)\", ")), (None, "(".to_string()));
        assert_eq!(scan("f(R'--[x]'").quote.map(|q| q.close()), Some("]--'".to_string()));
        assert_eq!(scan("f(r\"{x}\")").quote, None);
        // `r` that ends a longer name is a plain string after a name.
        assert_eq!(scan("paper\"(").quote, Some(Quote::Plain('"')));
        // `r"` without a bracket is an ordinary string.
        assert_eq!(scan("r\"x").quote, Some(Quote::Plain('"')));
    }

    #[test]
    fn commas_count_arguments_of_the_innermost_bracket() {
        let s = scan("f(a, g(b, c), ");
        assert_eq!(s.brackets.len(), 1);
        assert_eq!((s.brackets[0].commas, s.brackets[0].arg_start), (2, 13));
    }

    #[test]
    fn punctuation_in_a_special_operator_is_part_of_it() {
        let s = scan("f(x %,% y, z");
        assert_eq!((s.brackets[0].commas, s.brackets[0].arg_start), (1, 10));
        assert_eq!(open("f(x %(% y)"), "");
        for op in ["%%", "%in%", "%>%", "%)%", "%[[%", "%{}%", "%\"%", "%'%", "%#%", "%`%", "%\\%", "%a b,%", "%é(%"] {
            // `\` escapes nothing here, and a second operator reads the same.
            let text = format!("f(x {op} y {op} z, ");
            let s = scan(&text);
            assert_eq!((&s.quote, s.comment, s.operator, open(&text)), (&None, false, false, "(".into()), "{op}");
            assert_eq!(s.brackets[0].commas, 1, "{op}");
        }
        assert_eq!(open("f(a%%(b"), "((");
        assert_eq!(scan("x %in%r\"(a)").quote, Some(Quote::Raw { close: ")\"".into() }));
    }

    #[test]
    fn percent_in_strings_comments_and_names_is_not_an_operator() {
        for text in ["f(\"%\", ", "f('%', ", "f(r\"(%)\", ", "f(`a%b`, ", "f(x, # 5%\n"] {
            let s = scan(text);
            assert_eq!((s.operator, s.brackets[0].commas), (false, 1), "{text}");
        }
        assert!(!scan("x # %").operator);
        assert_eq!(scan("\"%").quote, Some(Quote::Plain('"')));
    }

    #[test]
    fn an_unfinished_operator_ends_with_its_line() {
        for text in ["f(x %", "f(x %in", "f(x %(", "f(x %\"", "f(x %#"] {
            let s = scan(text);
            assert_eq!((s.operator, &s.quote, s.comment, open(text)), (true, &None, false, "(".into()), "{text}");
        }
        let s = scan("f(x %\"(\ng(y, ");
        assert_eq!((s.operator, s.quote, s.brackets.len()), (false, None, 2));
        assert_eq!(s.brackets[1].commas, 1);
    }
}
