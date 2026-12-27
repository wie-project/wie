//! The line a program on a pseudo console reads (`ENABLE_LINE_INPUT`), typed
//! and edited in the terminal. The host terminal edits its lines itself; a
//! pseudo console's terminal only sends keys.

use super::pty::{PseudoConsole, cell_width};
use super::{InputRecord, KeyEvent, input};

const VK_BACK: u16 = 0x08;
const VK_RETURN: u16 = 0x0D;
const VK_ESCAPE: u16 = 0x1B;
const VK_END: u16 = 0x23;
const VK_HOME: u16 = 0x24;
const VK_LEFT: u16 = 0x25;
const VK_UP: u16 = 0x26;
const VK_RIGHT: u16 = 0x27;
const VK_DOWN: u16 = 0x28;
const VK_DELETE: u16 = 0x2E;

/// How a line is asked for.
#[derive(Debug, Clone, Default)]
pub(crate) struct Request {
    pub(crate) echo: bool,
    /// Text already on the screen, left of the cursor.
    pub(crate) initial: String,
    /// Control characters that end the read, by bit (`dwCtrlWakeupMask`).
    pub(crate) wakeup: u32,
}

/// What was typed.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Line {
    pub(crate) text: String,
    /// `dwControlKeyState` of the key that ended the read.
    pub(crate) control_keys: u32,
}

/// Read one line. `None` when `stop` came first.
pub(crate) fn read(
    console: &PseudoConsole,
    request: &Request,
    stop: &dyn Fn() -> bool,
) -> Option<Line> {
    let mut editor = Editor::start(console, request);
    let mut high_surrogate = None;
    loop {
        for record in console.next_records(stop)? {
            let InputRecord::Key(key) = record else {
                continue;
            };
            if !key.key_down {
                continue;
            }
            // A character beyond the BMP comes as two keys.
            let units: Vec<u16> = high_surrogate
                .take()
                .into_iter()
                .chain([key.unit])
                .collect();
            let character = match char::decode_utf16(units).next() {
                Some(Ok(character)) => character,
                _ => {
                    high_surrogate = Some(key.unit);
                    continue;
                }
            };
            if let Some(line) = editor.press(key, character) {
                return Some(line);
            }
        }
    }
}

struct Editor<'a> {
    console: &'a PseudoConsole,
    echo: bool,
    wakeup: u32,
    text: Vec<char>,
    /// Where the next character goes, in `text`.
    at: usize,
    /// The screen column of the first character.
    column: usize,
    /// Cells between the first character and the cursor on the screen.
    shown: usize,
    /// How many lines back in the history the text is from.
    back: usize,
}

/// What a character looks like: `^Z` for a control character.
fn picture(character: char) -> String {
    match character {
        '\t' => " ".to_owned(),
        '\0'..='\x1f' => {
            let letter = u32::from(character).saturating_add(0x40);
            format!("^{}", char::from_u32(letter).unwrap_or('?'))
        }
        _ => character.to_string(),
    }
}

fn cells(text: &[char]) -> usize {
    text.iter()
        .flat_map(|&character| picture(character).chars().collect::<Vec<_>>())
        .map(|character| usize::from(cell_width(character)))
        .sum()
}

impl<'a> Editor<'a> {
    fn start(console: &'a PseudoConsole, request: &Request) -> Self {
        let text: Vec<char> = request.initial.chars().collect();
        let shown = cells(&text);
        let width = usize::from(console.size().0);
        let cursor = usize::try_from(console.cursor().x).unwrap_or(0);
        // The text may have started some rows further up.
        let rows = shown.div_ceil(width).saturating_mul(width);
        let column = cursor.saturating_add(rows).saturating_sub(shown) % width;
        Self {
            console,
            echo: request.echo,
            wakeup: request.wakeup,
            at: text.len(),
            text,
            column,
            shown,
            back: 0,
        }
    }

    /// Handle one key; the line, when it ends it.
    fn press(&mut self, key: KeyEvent, character: char) -> Option<Line> {
        let by_word = key.control_key_state & input::LEFT_CTRL_PRESSED != 0;
        let code = u32::from(character);
        if (1..32).contains(&code) && self.wakeup & 1_u32.wrapping_shl(code) != 0 {
            self.text.insert(self.at, character);
            return Some(self.end(key));
        }
        match key.virtual_key_code {
            VK_RETURN => {
                self.move_to(self.text.len());
                if self.echo {
                    self.console.write(b"\r\n");
                    self.console.remember(&self.line());
                }
                self.text.extend(['\r', '\n']);
                return Some(self.end(key));
            }
            VK_ESCAPE => self.replace(String::new()),
            VK_BACK if self.at > 0 => {
                self.at = self.at.saturating_sub(1);
                self.text.remove(self.at);
                self.draw();
            }
            VK_DELETE if self.at < self.text.len() => {
                self.text.remove(self.at);
                self.draw();
            }
            VK_HOME => self.move_to(0),
            VK_END => self.move_to(self.text.len()),
            VK_LEFT if by_word => self.move_to(self.word_left()),
            VK_LEFT => self.move_to(self.at.saturating_sub(1)),
            VK_RIGHT if by_word => self.move_to(self.word_right()),
            VK_RIGHT => self.move_to(self.at.saturating_add(1).min(self.text.len())),
            VK_UP => self.recall(self.back.saturating_add(1)),
            VK_DOWN => self.recall(self.back.saturating_sub(1)),
            VK_BACK => {}
            _ if character == '\0' => {}
            _ => {
                self.text.insert(self.at, character);
                self.at = self.at.saturating_add(1);
                if self.at < self.text.len() || !self.append(character) {
                    self.draw();
                }
            }
        }
        None
    }

    fn line(&self) -> String {
        self.text.iter().collect()
    }

    fn end(&self, key: KeyEvent) -> Line {
        Line {
            text: self.line(),
            control_keys: key.control_key_state,
        }
    }

    fn word_left(&self) -> usize {
        let before = self.text.get(..self.at).unwrap_or(&[]);
        let word = before.iter().rposition(|&character| character != ' ');
        let gap = word.and_then(|end| before.get(..end)?.iter().rposition(|&c| c == ' '));
        gap.map_or(0, |gap| gap.saturating_add(1))
    }

    fn word_right(&self) -> usize {
        let after = self.text.get(self.at..).unwrap_or(&[]);
        let mut rest = after.iter().enumerate().skip_while(|(_, c)| **c != ' ');
        let next = rest.find(|(_, c)| **c != ' ').map(|(offset, _)| offset);
        next.map_or(self.text.len(), |offset| self.at.saturating_add(offset))
    }

    fn recall(&mut self, back: usize) {
        if back == 0 {
            self.replace(String::new());
        } else if let Some(line) = self.console.history(back) {
            self.replace(line);
        } else {
            return;
        }
        self.back = back;
    }

    fn replace(&mut self, line: String) {
        self.text = line.chars().collect();
        self.at = self.text.len();
        self.back = 0;
        self.draw();
    }

    fn move_to(&mut self, at: usize) {
        self.at = at;
        let sequence = self.cursor_to(cells(self.text.get(..at).unwrap_or(&[])));
        self.send(&sequence);
    }

    /// Show one more character at the end, if the row has room for it.
    fn append(&mut self, character: char) -> bool {
        let width = usize::from(self.console.size().0);
        let end = self.shown.saturating_add(cells(&[character]));
        let column = self.column.saturating_add(self.shown) % width;
        if column.saturating_add(end.saturating_sub(self.shown)) >= width {
            return false;
        }
        self.shown = end;
        self.send(&picture(character));
        true
    }

    /// The sequence that takes the cursor to `cell`, counted from the start.
    fn cursor_to(&mut self, cell: usize) -> String {
        let width = usize::from(self.console.size().0);
        let from = self.column.saturating_add(self.shown) / width;
        let target = self.column.saturating_add(cell);
        let (row, column) = (target / width, target % width);
        self.shown = cell;
        let mut sequence = String::from("\r");
        if row < from {
            sequence.push_str(&format!("\x1b[{}A", from.saturating_sub(row)));
        } else if row > from {
            sequence.push_str(&format!("\x1b[{}B", row.saturating_sub(from)));
        }
        if column > 0 {
            sequence.push_str(&format!("\x1b[{column}C"));
        }
        sequence
    }

    /// Show the line as it is now.
    ///
    /// shortcut: a wide character that does not fit at the end of a row leaves
    /// a gap this does not count.
    fn draw(&mut self) {
        let width = usize::from(self.console.size().0);
        let mut sequence = self.cursor_to(0);
        for &character in &self.text {
            sequence.push_str(&picture(character));
        }
        self.shown = cells(&self.text);
        let end = self.column.saturating_add(self.shown);
        if end > 0 && end.is_multiple_of(width) {
            // The terminal waits with the wrap for one more character.
            sequence.push_str(" \r");
        }
        sequence.push_str("\x1b[J");
        let at = cells(self.text.get(..self.at).unwrap_or(&[]));
        sequence.push_str(&self.cursor_to(at));
        self.send(&sequence);
    }

    fn send(&self, sequence: &str) {
        if self.echo {
            self.console.write(sequence.as_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::pty::tests::{console, sent};
    use super::*;

    fn typed(console: &PseudoConsole, keys: &str) -> Option<Line> {
        console.type_for_test(keys);
        let request = Request {
            echo: true,
            wakeup: 1 << 9,
            ..Request::default()
        };
        // Each look for a key asks once: give up after the last of them.
        let left = std::cell::Cell::new(keys.len());
        let stop = || left.replace(left.get().saturating_sub(1)) == 0;
        read(console, &request, &stop)
    }

    #[test]
    fn a_line_is_edited_before_the_program_gets_it() {
        let (console, terminal) = console((80, 25));
        let line = typed(&console, "helo\x1b[Dl\x1b[F!x\x7f\r").expect("a line");
        assert_eq!(line.text, "hello!\r\n");
        assert!(sent(&terminal).starts_with("helo"));
        // Home, a word to the right, Delete.
        let line = typed(&console, "echo one two\x1b[H\x1b[1;5C\x1b[3~\r").expect("a line");
        assert_eq!(line.text, "echo ne two\r\n");
        // Escape clears the line; the history comes back with the arrow.
        let line = typed(&console, "junk\x1b[A\x1b[A\r").expect("a line");
        assert_eq!(line.text, "hello!\r\n");
    }

    #[test]
    fn a_wakeup_character_ends_the_read_with_itself_in_place() {
        let (console, _terminal) = console((80, 25));
        let line = typed(&console, "cd Pr\t").expect("a line");
        assert_eq!(line.text, "cd Pr\t");
        assert_eq!(typed(&console, "unfinished"), None);
    }

    #[test]
    fn a_long_line_is_drawn_over_the_rows_it_fills() {
        let (console, terminal) = console((10, 5));
        console.write(b"C:\\>");
        let line = typed(&console, "0123456789\x1b[H>\r").expect("a line");
        assert_eq!(line.text, ">0123456789\r\n");
        assert!(sent(&terminal).contains("\x1b[1A"));
        assert_eq!(console.cursor().x, 0);
        assert_eq!(console.cursor().y, 2);
    }
}
