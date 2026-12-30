//! Text that comes from elsewhere (a server, a file name, a session's title),
//! made fit to print on a terminal or to copy into a shell.

use crate::agents::via_gateway::shell_quote;

/// Text from elsewhere (a session's title, a file name) as printed on a
/// terminal: text with a control character (an escape sequence, a carriage
/// return, a newline) is quoted and escaped, so that it can neither steer
/// the terminal nor pass for other lines. JSON output keeps the text as it
/// is.
pub fn shown(text: &str) -> String {
    if text.chars().any(char::is_control) {
        format!("{text:?}")
    } else {
        text.to_string()
    }
}

/// `text`, which may be several lines, as printed on a terminal: every
/// control character but the line breaks is escaped. For what is put
/// together from parts that should each be [`shown`] already: one that is
/// not still cannot steer the terminal.
pub fn printable_lines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if c.is_control() && c != '\n' {
            out.extend(c.escape_debug());
        } else {
            out.push(c);
        }
    }
    out
}

/// A session's id as an argument in a command to copy: quoted for the shell
/// when it holds anything but what an id is made of, for it may come from the
/// server.
pub fn as_argument(id: &str) -> String {
    let id = shown(id);
    if !id.is_empty()
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_".contains(c))
    {
        id
    } else {
        shell_quote(&id)
    }
}

/// A title without the space around it; none when that leaves nothing.
pub fn named(title: Option<&str>) -> Option<&str> {
    title.map(str::trim).filter(|t| !t.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_id_in_a_command_to_copy_is_one_word_to_the_shell() {
        let id = "01a2563d-14c1-7483-b52c-4197d64c6f3a";
        assert_eq!(as_argument(id), id);
        for id in ["", "a b", "$(touch x)", "`x`;y", "it's", "\n$(x)", "a\"b"] {
            let output = std::process::Command::new("sh")
                .args(["-c", &format!("printf '%s|' {}", as_argument(id))])
                .output()
                .unwrap();
            let words = String::from_utf8(output.stdout).unwrap();
            assert_eq!(words, format!("{}|", shown(id)), "{id:?}");
        }
    }

    #[test]
    fn a_blank_title_is_none() {
        assert_eq!(named(Some("  Fix it ")), Some("Fix it"));
        assert_eq!(named(Some("  ")), None);
        assert_eq!(named(None), None);
    }
}
