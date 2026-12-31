//! A command line of `bash`, read conservatively: a list of simple commands made of literal words, or a refusal.
//!
//! This is no general shell parser. It accepts the part of the language in which the text itself says which programs
//! run and with which arguments, and refuses everything else: every expansion (`$x`, `$(…)`, backticks, globs,
//! braces, `~`), process substitution, here-documents, redirections to files, assignments, functions, groups, loops, `&`,
//! and every character that `bash`, `dash` or a locale might read in another way. A refusal is never an error for the
//! user: the command is asked about. Quoted text is read as UTF-8; the shell is started with a character set that reads
//! it the same (`read_bytes_as_written` of [`crate::shell`], applied wherever one starts).
//!
//! The rule for changing this file: accept a form only when every shell the `bash` tool may use splits it into the
//! same words. The tests compare accepted commands with what a real `bash` runs.

/// The longest command line that is read; a longer one is asked about.
pub const MAX_COMMAND_BYTES: usize = 16 * 1024;
/// The most commands in a line that is read.
pub const MAX_COMMANDS: usize = 50;

/// One program run with literal arguments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SimpleCommand {
    /// The program and its arguments, quotes and escapes taken off. Never empty.
    pub words: Vec<String>,
    /// Its input is the output of the command before it.
    pub piped_input: bool,
    /// It starts only when the command before it succeeded (`&&`).
    pub after_success: bool,
}

/// Why a command line is not covered by any rule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal(pub &'static str);

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

/// Characters that stand for themselves in an unquoted word, wherever they are in it. `~`, `!`, `#` and `=` have
/// rules of their own below; everything else must be quoted.
fn plain(character: char) -> bool {
    character.is_ascii_alphanumeric() || "_-./:,+@%^=".contains(character)
}

/// Whether `character` is shown as nothing, as another character's space, or moves what follows it.
pub fn hidden(character: char) -> bool {
    character.is_control()
        || character.is_whitespace() && character != ' '
        || matches!(character,
            '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{115f}' | '\u{1160}' | '\u{17b4}' | '\u{17b5}'
            | '\u{180b}'..='\u{180f}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}' | '\u{2800}' | '\u{3164}' | '\u{fe00}'..='\u{fe0f}' | '\u{feff}'
            | '\u{ffa0}' | '\u{fff9}'..='\u{fffb}' | '\u{1d173}'..='\u{1d17a}' | '\u{e0000}'..='\u{e0fff}')
}

/// Words that start a compound command, or change how what follows is run.
const RESERVED: &[&str] = &[
    "!", "[[", "]]", "{", "}", "case", "coproc", "do", "done", "elif", "else", "esac", "fi", "for",
    "function", "if", "in", "select", "then", "time", "until", "while",
];

struct Reader<'a> {
    text: &'a str,
    at: usize,
}

impl Reader<'_> {
    fn peek(&self) -> Option<char> {
        self.text[self.at..].chars().next()
    }

    fn next(&mut self) -> Option<char> {
        let character = self.peek()?;
        self.at += character.len_utf8();
        Some(character)
    }

    fn take(&mut self, wanted: &str) -> bool {
        let found = self.text[self.at..].starts_with(wanted);
        if found {
            self.at += wanted.len();
        }
        found
    }

    fn blanks(&mut self) {
        while matches!(self.peek(), Some(' ' | '\t')) {
            self.at += 1;
        }
    }

    /// Whether a word ends here.
    fn at_word_end(&self) -> bool {
        matches!(
            self.peek(),
            None | Some(' ' | '\t' | '\n' | ';' | '|' | '&')
        )
    }

    /// What follows a `<` or `>` (already taken): only `/dev/null` and copies of the output streams.
    fn redirection(&mut self, operator: char) -> Result<(), Refusal> {
        const FILE: Refusal = Refusal("it redirects to or from a file");
        match self.peek() {
            Some('(') => return Err(Refusal("it uses process substitution")),
            Some('<') if operator == '<' => return Err(Refusal("it uses a here-document")),
            Some('&') if operator == '>' => {
                self.at += 1;
                return if matches!(self.next(), Some('1' | '2')) && self.at_word_end() {
                    Ok(())
                } else {
                    Err(FILE)
                };
            }
            _ => {}
        }
        self.blanks();
        if self.take("/dev/null") && self.at_word_end() {
            Ok(())
        } else {
            Err(FILE)
        }
    }

    /// The word that starts here; `None` when what starts here was a redirection.
    fn word(&mut self) -> Result<Option<String>, Refusal> {
        let start = self.at;
        let mut word = String::new();
        while !self.at_word_end() {
            let first = self.at == start;
            let character = self.next().expect("not at the end");
            match character {
                '\'' => loop {
                    match self.next() {
                        Some('\'') => break,
                        Some(inner) => word.push(inner),
                        None => return Err(Refusal("a quote is not closed")),
                    }
                },
                '"' => loop {
                    match self.next() {
                        Some('"') => break,
                        Some('$' | '`') => return Err(Refusal("it uses an expansion")),
                        Some('\\') => match self.next() {
                            Some(escaped @ ('$' | '`' | '"' | '\\')) => word.push(escaped),
                            Some('\n') => {
                                return Err(Refusal("a line is continued with a backslash"))
                            }
                            Some(other) => {
                                word.push('\\');
                                word.push(other);
                            }
                            None => return Err(Refusal("a quote is not closed")),
                        },
                        Some(inner) => word.push(inner),
                        None => return Err(Refusal("a quote is not closed")),
                    }
                },
                '\\' => match self.next() {
                    Some(escaped) if escaped.is_ascii_graphic() || escaped == ' ' => {
                        word.push(escaped)
                    }
                    _ => return Err(Refusal("a line is continued with a backslash")),
                },
                '<' | '>' => {
                    // The digits right before it name a stream; any other text is a word of its own, which
                    // would have to be told from it: refused.
                    let before = &self.text[start..self.at - 1];
                    let stream = match character {
                        '>' => matches!(before, "" | "1" | "2"),
                        _ => before.is_empty(),
                    };
                    if !stream {
                        return Err(Refusal("a redirection follows a word without a space"));
                    }
                    self.redirection(character)?;
                    return Ok(None);
                }
                '$' | '`' => return Err(Refusal("it uses an expansion")),
                '*' | '?' | '[' | ']' => return Err(Refusal("it uses a file name pattern")),
                '{' | '}' => return Err(Refusal("it uses braces")),
                '(' | ')' => return Err(Refusal("it uses a group, a subshell or a function")),
                // A home folder at the start of a word or of a value.
                '~' if first || word.ends_with([':', '=']) => {
                    return Err(Refusal("it names a home folder with `~`"))
                }
                '#' if first => return Err(Refusal("it holds a comment")),
                '~' | '#' | '!' => word.push(character),
                other if plain(other) => word.push(other),
                _ => return Err(Refusal("it holds a character that must be quoted")),
            }
        }
        Ok(Some(word))
    }
}

/// The simple commands of `text`, in order.
pub fn parse(text: &str) -> Result<Vec<SimpleCommand>, Refusal> {
    if text.len() > MAX_COMMAND_BYTES {
        return Err(Refusal("it is too long"));
    }
    // Quoted or not: such a character cannot be shown to a person as it is. A line break or a tab can.
    if text
        .chars()
        .any(|character| hidden(character) && !matches!(character, '\n' | '\t'))
    {
        return Err(Refusal("it holds a hidden or unusual character"));
    }
    let mut reader = Reader { text, at: 0 };
    let mut commands: Vec<SimpleCommand> = Vec::new();
    // How the command that is read next follows the one before it.
    let (mut piped_input, mut after_success) = (false, false);
    // A command must follow (`&&`, `||`, `|`).
    let mut wanted = false;
    loop {
        let mut words = Vec::new();
        let mut redirected = false;
        loop {
            reader.blanks();
            if reader.at_word_end() {
                break;
            }
            match reader.word()? {
                Some(word) => words.push(word),
                None => redirected = true,
            }
        }
        let empty = words.is_empty();
        if empty && redirected {
            return Err(Refusal("a redirection stands without a command"));
        }
        if !empty {
            check_program(&words[0])?;
            if commands.len() == MAX_COMMANDS {
                return Err(Refusal("it holds too many commands"));
            }
            commands.push(SimpleCommand {
                words,
                piped_input,
                after_success,
            });
            wanted = false;
        }
        // The operator after the command.
        let newline = reader.peek() == Some('\n');
        if empty && !newline && reader.peek().is_some() {
            return Err(Refusal("an operator stands without a command"));
        }
        (piped_input, after_success) = if newline {
            reader.at += 1;
            if wanted {
                // `a &&`, line break, `b`: the operator still holds.
                (piped_input, after_success)
            } else {
                (false, false)
            }
        } else if reader.take("&&") {
            wanted = true;
            (false, true)
        } else if reader.take("||") {
            wanted = true;
            (false, false)
        } else if reader.take("|") {
            if reader.peek() == Some('&') {
                return Err(Refusal("it uses `|&`"));
            }
            wanted = true;
            (true, false)
        } else if reader.take(";") {
            if matches!(reader.peek(), Some(';' | '&')) {
                return Err(Refusal("it uses `;;` or `;&`"));
            }
            (false, false)
        } else if reader.take("&") {
            return Err(Refusal(
                "it runs a command in the background, or redirects with `&>`",
            ));
        } else {
            break;
        };
    }
    if wanted {
        return Err(Refusal("an operator stands without a command"));
    }
    if commands.is_empty() {
        return Err(Refusal("it is empty"));
    }
    Ok(commands)
}

/// A program's name is plain ASCII: no assignment (`A=b`), no look-alike, no reserved word, no option.
pub(super) fn check_program(name: &str) -> Result<(), Refusal> {
    if RESERVED.contains(&name) {
        return Err(Refusal("it uses a shell keyword"));
    }
    if name.contains('=') {
        return Err(Refusal("it sets a variable for the command"));
    }
    let plain = name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "_-./+".contains(c));
    if name.is_empty() || !plain || name.starts_with(['-', '+']) || name == "." || name == ".." {
        return Err(Refusal("the program's name is unusual"));
    }
    Ok(())
}

/// `words` as a command line that [`parse`] reads back as the same words.
pub fn quote(words: &[String]) -> String {
    words
        .iter()
        .map(|word| {
            let bare = !word.is_empty() && word.chars().all(plain);
            if bare {
                word.clone()
            } else {
                format!("'{}'", word.replace('\'', "'\\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}
