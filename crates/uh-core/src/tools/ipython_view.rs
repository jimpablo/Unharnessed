//! The model's view of a cell's output: the text an `ipython` result carries.
//!
//! Everything a cell printed stays in the kernel (`_out[N]`), so the view
//! does not have to carry it all: past one budget for the whole result, each
//! part keeps its head and its tail and names where the rest is. Small parts
//! stay whole while large ones share what is left. The text reads as a
//! terminal shows it: a carriage return overwrites its line, and color codes
//! are gone; past the budget, runs of a repeated line collapse into a count.

use std::borrow::Cow;
use std::fmt::Write as _;

use crate::kernel::shared::StreamCut;

/// Characters of cell output one result shows the model, across stdout,
/// stderr, the result, the traceback and background output.
pub const MODEL_OUTPUT_BUDGET_CHARS: usize = 30_000;

/// The farthest a cut moves to reach a line boundary.
const LINE_SNAP_CHARS: usize = 256;
/// A run of identical lines collapses from this many lines on.
const REPEAT_RUN_MIN: usize = 3;
/// ... and only when it saves at least this many characters.
const REPEAT_SAVING_MIN: usize = 64;

/// One part of a cell's output.
#[derive(Debug, Clone, Default)]
pub struct OutputPart<'a> {
    /// The kept text: the whole part, or its head and tail joined.
    pub text: &'a str,
    /// Where the kernel's cap dropped the middle of `text`.
    pub cut: Option<StreamCut>,
    /// Where the model reads the whole text (`_out[7].stdout`).
    pub pointer: Option<String>,
    /// The end matters most (a traceback names its exception last).
    pub keep_tail: bool,
}

/// The text as a terminal shows it: on each line a carriage return sends
/// the cursor back, so later text overwrites earlier (a progress bar ends as
/// its last state), and CSI/OSC escape sequences (colors, titles, links) are
/// dropped. A carriage return that ends its line (`\r\n`) stays.
#[must_use]
pub fn render_terminal(text: &str) -> Cow<'_, str> {
    let stripped = strip_escapes(text);
    if !stripped.contains('\r') {
        return stripped;
    }
    let mut out = String::with_capacity(stripped.len());
    for line in stripped.split_inclusive('\n') {
        let (body, newline) = match line.strip_suffix('\n') {
            Some(body) => (body, "\n"),
            None => (line, ""),
        };
        let (body, crlf) = match body.strip_suffix('\r') {
            Some(body) => (body, "\r"),
            None => (body, ""),
        };
        if body.contains('\r') {
            let mut screen: Vec<char> = Vec::new();
            for segment in body.split('\r') {
                for (column, ch) in segment.chars().enumerate() {
                    if column < screen.len() {
                        screen[column] = ch;
                    } else {
                        screen.push(ch);
                    }
                }
            }
            out.extend(screen);
        } else {
            out.push_str(body);
        }
        out.push_str(crlf);
        out.push_str(newline);
    }
    Cow::Owned(out)
}

/// The longest escape sequence dropped whole; a longer one is not one.
const MAX_ESCAPE_CHARS: usize = 256;

/// Drop complete CSI (`ESC [ ... final`) and OSC (`ESC ] ... BEL|ESC \`)
/// sequences. A sequence cut short (the text ends inside it) goes too. One
/// that never completes on its line — no final byte, no terminator before
/// the newline or within [`MAX_ESCAPE_CHARS`] — is not a sequence: only its
/// ESC goes, and every character after it stays. A lone ESC stays.
fn strip_escapes(text: &str) -> Cow<'_, str> {
    if !text.contains('\u{1b}') {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('\u{1b}') {
        out.push_str(&rest[..at]);
        let after = &rest[at + 1..];
        rest = match escape_len(after) {
            Some(len) => &after[len..],
            None if after.starts_with(['[', ']']) => after,
            None => {
                out.push('\u{1b}');
                after
            }
        };
    }
    out.push_str(rest);
    Cow::Owned(out)
}

/// The byte length of the sequence that `after` (the text past an ESC)
/// starts, when it is one to drop: complete, or cut short by the text's end.
fn escape_len(after: &str) -> Option<usize> {
    let mut chars = after.char_indices();
    let (_, kind) = chars.next()?;
    match kind {
        '[' => {
            // Parameter and intermediate bytes, then one final byte.
            for (count, (i, ch)) in chars.enumerate() {
                if count >= MAX_ESCAPE_CHARS {
                    return None;
                }
                if ('\u{40}'..='\u{7e}').contains(&ch) {
                    return Some(i + ch.len_utf8());
                }
                if !('\u{20}'..='\u{3f}').contains(&ch) {
                    return None;
                }
            }
            Some(after.len())
        }
        ']' => {
            let mut previous_escape = false;
            for (count, (i, ch)) in chars.enumerate() {
                if count >= MAX_ESCAPE_CHARS || ch == '\n' {
                    return None;
                }
                if ch == '\u{7}' || (previous_escape && ch == '\\') {
                    return Some(i + ch.len_utf8());
                }
                previous_escape = ch == '\u{1b}';
            }
            Some(after.len())
        }
        _ => None,
    }
}

/// Collapse each run of identical non-blank lines into its first line and a
/// count, where that saves enough to matter.
#[must_use]
pub fn collapse_repeated_lines(text: &str) -> Cow<'_, str> {
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let mut out = String::new();
    let mut changed = false;
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let mut run = 1;
        while i + run < lines.len() && lines[i + run] == line {
            run += 1;
        }
        let saving = (run - 1) * line.chars().count();
        // Only the last line can lack its newline, so a run of two or more
        // always ends in one.
        if run >= REPEAT_RUN_MIN && saving >= REPEAT_SAVING_MIN && !line.trim().is_empty() {
            out.push_str(line);
            let _ = writeln!(
                out,
                "[... the line above repeats {} more times ...]",
                group_thousands(run - 1)
            );
            changed = true;
        } else {
            for _ in 0..run {
                out.push_str(line);
            }
        }
        i += run;
    }
    if changed {
        Cow::Owned(out)
    } else {
        Cow::Borrowed(text)
    }
}

/// `1234567` as `1,234,567`.
#[must_use]
pub fn group_thousands(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// The marker standing where characters were left out.
#[must_use]
pub fn omission_marker(omitted: usize, pointer: Option<&str>) -> String {
    omission_marker_kept(omitted, pointer, 0)
}

/// The marker standing where characters were left out, when the kernel's
/// record behind `pointer` lost `unkept` of them: it never promises more
/// than the record holds.
#[must_use]
pub fn omission_marker_kept(omitted: usize, pointer: Option<&str>, unkept: usize) -> String {
    match pointer {
        Some(pointer) if unkept == 0 => format!(
            "\n[... {} characters omitted; read them from {pointer} ...]\n",
            group_thousands(omitted)
        ),
        Some(pointer) if unkept < omitted => format!(
            "\n[... {} characters omitted; {pointer} keeps all but {} of them ...]\n",
            group_thousands(omitted),
            group_thousands(unkept)
        ),
        _ => format!(
            "\n[... {} characters omitted ...]\n",
            group_thousands(omitted)
        ),
    }
}

/// One part split at the kernel's cut: head, dropped count, tail.
struct Sides {
    head: String,
    omitted: usize,
    tail: String,
}

impl Sides {
    fn new(part: &OutputPart<'_>) -> Self {
        let (head, omitted, tail) = match part.cut {
            Some(cut) if cut.at <= part.text.len() && part.text.is_char_boundary(cut.at) => {
                (&part.text[..cut.at], cut.omitted, &part.text[cut.at..])
            }
            _ => (part.text, 0, ""),
        };
        Self {
            head: render_terminal(head).into_owned(),
            omitted,
            tail: render_terminal(tail).into_owned(),
        }
    }

    fn chars(&self) -> usize {
        self.head.chars().count() + self.tail.chars().count()
    }

    fn collapse(&mut self) {
        if let Cow::Owned(head) = collapse_repeated_lines(&self.head) {
            self.head = head;
        }
        if let Cow::Owned(tail) = collapse_repeated_lines(&self.tail) {
            self.tail = tail;
        }
    }

    /// Keep `head_keep` chars of the head and `tail_keep` of the tail. A cut
    /// moves to a line boundary when one is near (within an eighth of what
    /// that side keeps, at most `LINE_SNAP_CHARS`): whole lines read better
    /// than a line cut in two, at the cost of a few more chars omitted.
    fn trim(&mut self, head_keep: usize, tail_keep: usize) {
        let head_chars = self.head.chars().count();
        let tail_chars = self.tail.chars().count();
        if head_keep < head_chars {
            let end = self
                .head
                .char_indices()
                .nth(head_keep)
                .map_or(self.head.len(), |(i, _)| i);
            let slack = (head_keep / 8).min(LINE_SNAP_CHARS);
            let window_start = self.head[..end]
                .char_indices()
                .rev()
                .nth(slack.saturating_sub(1))
                .map_or(0, |(i, _)| i);
            let end = match self.head[window_start..end].rfind('\n') {
                Some(newline) if slack > 0 => window_start + newline + 1,
                _ => end,
            };
            self.head.truncate(end);
            self.omitted += head_chars - self.head.chars().count();
        }
        if tail_keep < tail_chars {
            let start = self
                .tail
                .char_indices()
                .nth(tail_chars - tail_keep)
                .map_or(self.tail.len(), |(i, _)| i);
            let slack = (tail_keep / 8).min(LINE_SNAP_CHARS);
            let window_end = self.tail[start..]
                .char_indices()
                .nth(slack)
                .map_or(self.tail.len(), |(i, _)| start + i);
            let start = match self.tail[start..window_end].find('\n') {
                // A newline that ends the kept tail keeps it whole.
                Some(newline) if slack > 0 && start + newline + 1 < self.tail.len() => {
                    start + newline + 1
                }
                _ => start,
            };
            self.tail.drain(..start);
            self.omitted += tail_chars - self.tail.chars().count();
        }
    }

    /// Fit in `budget` chars: the head gets three quarters (a quarter for a
    /// tail-first part), the tail the rest, and either side's unused share
    /// goes to the other. A part without a cut keeps its tail from its end.
    fn fit(&mut self, budget: usize, keep_tail: bool) {
        if self.chars() <= budget {
            return;
        }
        if self.tail.is_empty() && self.omitted > 0 {
            // The kernel dropped this part's end: keep its head, one gap.
            self.trim(budget, 0);
            return;
        }
        let head_share = if keep_tail {
            budget / 4
        } else {
            budget - budget / 4
        };
        let tail_share = budget - head_share;
        if self.tail.is_empty() {
            // No cut yet: the tail is the end of the head, with room for its
            // cut to move to a line boundary.
            let head_chars = self.head.chars().count();
            let tail_room = (tail_share + (tail_share / 8).min(LINE_SNAP_CHARS)).min(head_chars);
            let start = self
                .head
                .char_indices()
                .nth(head_chars - tail_room)
                .map_or(self.head.len(), |(i, _)| i);
            self.tail = self.head.split_off(start);
        }
        let head_chars = self.head.chars().count();
        let tail_chars = self.tail.chars().count();
        let (head_keep, tail_keep) = if head_chars < head_share {
            (head_chars, (budget - head_chars).min(tail_chars))
        } else if tail_chars < tail_share {
            ((budget - tail_chars).min(head_chars), tail_chars)
        } else {
            (head_share, tail_share)
        };
        self.trim(head_keep, tail_keep);
    }

    fn render(self, pointer: Option<&str>, unkept: usize) -> String {
        if self.omitted == 0 {
            let mut text = self.head;
            text.push_str(&self.tail);
            return text;
        }
        let mut text = self.head;
        text.push_str(&omission_marker_kept(self.omitted, pointer, unkept));
        text.push_str(&self.tail);
        text
    }
}

/// Each part's view within `budget` characters for all of them together:
/// all of it when it fits; else repeated lines collapse, then the parts that
/// fit an equal share stay whole and the others share the rest, keeping their
/// heads and tails.
#[cfg(test)]
#[must_use]
pub fn compose_parts(parts: &[OutputPart<'_>], budget: usize) -> Vec<String> {
    compose_parts_kept(parts, &[], budget)
}

/// [`compose_parts`], where `unkept[i]` is how many characters the kernel's
/// record behind part `i`'s pointer lost (absent: none).
#[must_use]
pub fn compose_parts_kept(
    parts: &[OutputPart<'_>],
    unkept: &[usize],
    budget: usize,
) -> Vec<String> {
    let mut sides: Vec<Sides> = parts.iter().map(Sides::new).collect();
    let total = |sides: &[Sides]| sides.iter().map(Sides::chars).sum::<usize>();
    if total(&sides) > budget {
        for side in &mut sides {
            side.collapse();
        }
    }
    if total(&sides) > budget {
        // Water-filling: smallest first, each takes at most an equal share
        // of what the larger ones have not taken yet.
        let mut order: Vec<usize> = (0..sides.len()).collect();
        order.sort_by_key(|&i| sides[i].chars());
        let mut remaining = budget;
        for (rank, &i) in order.iter().enumerate() {
            let share = remaining / (order.len() - rank);
            let take = sides[i].chars().min(share);
            sides[i].fit(take, parts[i].keep_tail);
            remaining -= take;
        }
    }
    sides
        .into_iter()
        .zip(parts)
        .enumerate()
        .map(|(i, (side, part))| {
            side.render(part.pointer.as_deref(), unkept.get(i).copied().unwrap_or(0))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn part(text: &str) -> OutputPart<'_> {
        OutputPart {
            text,
            ..OutputPart::default()
        }
    }

    #[test]
    fn a_progress_bar_shows_its_last_state_and_crlf_stays() {
        assert_eq!(render_terminal("10%\r20%\r100%\n"), "100%\n");
        // Overwriting writes over the columns it reaches, like a terminal.
        assert_eq!(render_terminal("abcdef\rxy\n"), "xycdef\n");
        assert_eq!(render_terminal("a\r\nb\r\n"), "a\r\nb\r\n");
        assert_eq!(render_terminal("10%\r20%\r\n"), "20%\r\n");
        assert_eq!(render_terminal("no newline\rend"), "endnewline");
        assert_eq!(render_terminal("é\r🍁"), "🍁");
        assert!(matches!(render_terminal("plain\ntext"), Cow::Borrowed(_)));
    }

    #[test]
    fn color_and_link_escapes_are_dropped_but_a_lone_escape_stays() {
        assert_eq!(render_terminal("\u{1b}[31mred\u{1b}[0m ok"), "red ok");
        assert_eq!(render_terminal("\u{1b}[1;32;40mx\u{1b}[K"), "x");
        assert_eq!(
            render_terminal("\u{1b}]8;;http://a\u{7}link\u{1b}]8;;\u{1b}\\ after"),
            "link after"
        );
        assert_eq!(render_terminal("esc \u{1b} alone"), "esc \u{1b} alone");
        assert_eq!(render_terminal("cut \u{1b}["), "cut ");
    }

    #[test]
    fn runs_of_a_repeated_line_collapse_only_when_it_saves_enough() {
        let line = "warning: the same long message repeats here\n";
        let text = line.repeat(10);
        let collapsed = collapse_repeated_lines(&text);
        assert_eq!(
            collapsed,
            format!("{line}[... the line above repeats 9 more times ...]\n")
        );
        // Short runs, short lines and blank lines stay.
        assert!(matches!(
            collapse_repeated_lines(&line.repeat(2)),
            Cow::Borrowed(_)
        ));
        assert!(matches!(
            collapse_repeated_lines(&"ab\n".repeat(5)),
            Cow::Borrowed(_)
        ));
        assert!(matches!(
            collapse_repeated_lines(&" \n".repeat(500)),
            Cow::Borrowed(_)
        ));
        // A last line without its newline is another line.
        let last = format!("{}{}", line.repeat(3), line.trim_end());
        assert_eq!(
            collapse_repeated_lines(&last),
            format!(
                "{line}[... the line above repeats 2 more times ...]\n{}",
                line.trim_end()
            )
        );
    }

    #[test]
    fn output_within_the_budget_passes_through() {
        let views = compose_parts(&[part("out\n"), part("err\n"), part("42")], 100);
        assert_eq!(views, vec!["out\n", "err\n", "42"]);
        let exact = "x".repeat(100);
        assert_eq!(compose_parts(&[part(&exact)], 100), vec![exact.clone()]);
    }

    #[test]
    fn a_long_part_keeps_its_head_and_tail_and_names_where_the_rest_is() {
        let text: String = (0..1000)
            .map(|i| char::from(b'a' + (i % 26) as u8))
            .collect();
        let parts = [OutputPart {
            pointer: Some("_out[7].stdout".to_string()),
            ..part(&text)
        }];
        let view = &compose_parts(&parts, 100)[0];
        let marker = omission_marker(900, Some("_out[7].stdout"));
        assert_eq!(view, &format!("{}{marker}{}", &text[..75], &text[975..]));
    }

    #[test]
    fn a_traceback_keeps_more_of_its_end() {
        let text = "x".repeat(400) + "ValueError: boom";
        let parts = [OutputPart {
            keep_tail: true,
            ..part(&text)
        }];
        let view = &compose_parts(&parts, 100)[0];
        assert!(view.starts_with(&"x".repeat(25)));
        assert!(view.ends_with(&format!("{}ValueError: boom", "x".repeat(59))));
    }

    #[test]
    fn small_parts_stay_whole_and_large_ones_share_the_rest() {
        let big_out = "o".repeat(1000);
        let big_err = "e".repeat(1000);
        let views = compose_parts(&[part(&big_out), part("small"), part(&big_err)], 105);
        assert_eq!(views[1], "small");
        // The two large parts split the 100 that is left: 50 each.
        assert_eq!(visible(&views[0]), ("o".repeat(50), Some(950)));
        assert_eq!(visible(&views[2]), ("e".repeat(50), Some(950)));
    }

    #[test]
    fn a_kernel_cut_and_a_view_cut_make_one_gap_with_the_summed_count() {
        // The kernel kept 600 head + 200 tail of a 10,800-char stream.
        let kept = "h".repeat(600) + &"t".repeat(200);
        let parts = [OutputPart {
            text: &kept,
            cut: Some(StreamCut {
                at: 600,
                omitted: 10_000,
            }),
            pointer: Some("_out[3].stdout".to_string()),
            keep_tail: false,
        }];
        let view = &compose_parts(&parts, 100)[0];
        let marker = omission_marker(10_700, Some("_out[3].stdout"));
        assert_eq!(
            view,
            &format!("{}{marker}{}", "h".repeat(75), "t".repeat(25))
        );
        // Under the budget, the kernel's gap still shows.
        let view = &compose_parts(&parts, 10_000)[0];
        assert_eq!(
            view,
            &format!(
                "{}{}{}",
                "h".repeat(600),
                omission_marker(10_000, Some("_out[3].stdout")),
                "t".repeat(200)
            )
        );
    }

    /// The view without its marker, and the count the marker names.
    fn visible(view: &str) -> (String, Option<usize>) {
        let Some(start) = view.find("\n[... ") else {
            return (view.to_string(), None);
        };
        let end = view[start..]
            .find(" ...]\n")
            .map(|i| start + i + 6)
            .unwrap();
        let count: String = view[start + 6..]
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == ',')
            .filter(char::is_ascii_digit)
            .collect();
        (
            format!("{}{}", &view[..start], &view[end..]),
            count.parse().ok(),
        )
    }

    #[test]
    fn cuts_land_on_char_boundaries_and_count_what_they_drop() {
        let text = "é🍁a".repeat(300);
        for budget in [0, 1, 2, 3, 7, 64, 899, 900, 901] {
            let views = compose_parts(&[part(&text)], budget);
            let (shown, omitted) = visible(&views[0]);
            let shown_chars = shown.chars().count();
            assert_eq!(shown_chars, budget.min(900), "{budget}");
            assert_eq!(omitted.unwrap_or(0) + shown_chars, 900, "{budget}");
        }
    }

    #[test]
    fn repeated_lines_collapse_before_anything_is_cut() {
        let line = "step done: nothing changed in this iteration of the loop\n";
        let text = format!("start\n{}end\n", line.repeat(200));
        let view = &compose_parts(&[part(&text)], 1_000)[0];
        assert_eq!(
            view,
            &format!("start\n{line}[... the line above repeats 199 more times ...]\nend\n")
        );
    }

    #[test]
    fn cuts_move_to_a_near_line_boundary() {
        let mut lines = String::new();
        for i in 0..200 {
            let _ = writeln!(lines, "line {i:03} of the output");
        }
        let view = &compose_parts(&[part(&lines)], 1_000)[0];
        let (shown, omitted) = visible(view);
        // Whole lines on both sides of the marker.
        let marker = view.find("\n[... ").unwrap();
        assert!(view[..marker].ends_with('\n'), "{view}");
        assert!(view[marker..].contains("...]\nline "), "{view}");
        assert!(shown.chars().count() <= 1_000);
        assert_eq!(
            shown.chars().count() + omitted.unwrap(),
            lines.chars().count()
        );
        // No line boundary near the cut: it stays where the budget puts it.
        let long = "y".repeat(5_000);
        let (shown, _) = visible(&compose_parts(&[part(&long)], 1_000)[0]);
        assert_eq!(shown.chars().count(), 1_000);
    }

    #[test]
    fn thousands_are_grouped() {
        assert_eq!(group_thousands(0), "0");
        assert_eq!(group_thousands(999), "999");
        assert_eq!(group_thousands(1_000), "1,000");
        assert_eq!(group_thousands(1_234_567), "1,234,567");
    }
}
