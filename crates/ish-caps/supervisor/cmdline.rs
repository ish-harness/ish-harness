//! Windows: the command line a shell is started with. `std` only, and apart from the system calls, so that it
//! is tested on every system.
//!
//! An MSYS or Cygwin program splits its command line itself and takes what stands outside double quotes for a
//! pattern of its own: it expands wildcards and braces, removes quotes and reads `@file`. So every argument is
//! quoted. Inside the quotes it reads each `\\` as one backslash, where a Windows program does so only for
//! those in front of a quote.

/// `arg` in double quotes, so that the program it starts is given exactly `arg`: by the rules of an MSYS or
/// Cygwin program when `msys`, else by those of the Microsoft C runtime.
pub fn quote(arg: &str, msys: bool) -> String {
    let mut out = String::from("\"");
    let mut backslashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                out.push_str(&"\\".repeat(backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            _ => {
                out.push_str(&"\\".repeat(if msys { backslashes * 2 } else { backslashes }));
                out.push(c);
                backslashes = 0;
            }
        }
    }
    out.push_str(&"\\".repeat(backslashes * 2));
    out.push('"');
    out
}

/// The command line of `command`, its program first; `msys`: the program is MSYS's or Cygwin's. When
/// `verbatim`, the last argument goes as it is, for a program that reads the line itself (`cmd.exe /C`), and
/// the others are quoted only when they need it, as such a program expects its switches.
pub fn command_line(command: &[String], verbatim: bool, msys: bool) -> String {
    let argument = |(i, arg): (usize, &String)| {
        let plain = !arg.is_empty() && !arg.contains([' ', '\t', '"', '\n']);
        if verbatim && (i + 1 == command.len() || plain) {
            arg.clone()
        } else if i == 0 {
            // The program's name is taken as it stands between the quotes: nothing in it is escaped.
            format!("\"{arg}\"")
        } else {
            quote(arg, msys)
        }
    };
    command
        .iter()
        .enumerate()
        .map(argument)
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::command_line;

    fn line(command: &[&str], verbatim: bool, msys: bool) -> String {
        command_line(
            &command.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            verbatim,
            msys,
        )
    }

    /// An argument without a space is quoted too: a shell would else expand it before it runs it.
    #[test]
    fn every_argument_of_a_shell_is_quoted() {
        let bash = r"C:\Program Files\Git\bin\bash.exe";
        for (command, quoted) in [
            ("./t*.sh", r#""./t*.sh""#),
            ("echo'$HOME'", r#""echo'$HOME'""#),
            ("echo{a,b}", r#""echo{a,b}""#),
            ("@list", r#""@list""#),
            ("", r#""""#),
        ] {
            let expected = format!(r#""C:\Program Files\Git\bin\bash.exe" "-c" {quoted}"#);
            assert_eq!(line(&[bash, "-c", command], false, true), expected);
            assert_eq!(line(&[bash, "-c", command], false, false), expected);
        }
    }

    #[test]
    fn backslashes_and_quotes_reach_the_program_as_they_are() {
        let shell = r"C:\msys64\usr\bin\bash.exe";
        let command = r#"printf 'a\\b\n' "c\"d" e\"#;
        assert_eq!(
            line(&[shell, "-c", command], false, true),
            r#""C:\msys64\usr\bin\bash.exe" "-c" "printf 'a\\\\b\\n' \"c\\\"d\" e\\""#
        );
        assert_eq!(
            line(&[shell, "-c", command], false, false),
            r#""C:\msys64\usr\bin\bash.exe" "-c" "printf 'a\\b\n' \"c\\\"d\" e\\""#
        );
    }

    #[test]
    fn a_program_that_reads_the_line_itself_is_given_it_as_it_is() {
        let cmd = r"C:\Windows\System32\cmd.exe";
        assert_eq!(
            line(&[cmd, "/C", r#"echo "a b" *"#], true, false),
            r#"C:\Windows\System32\cmd.exe /C echo "a b" *"#
        );
        assert_eq!(
            line(&[r"C:\a b\cmd.exe", "/C", "x"], true, false),
            r#""C:\a b\cmd.exe" /C x"#
        );
    }
}
