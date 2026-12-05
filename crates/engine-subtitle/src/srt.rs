//! SubRip (`.srt`) files: numbered blocks of a timing line and text.
//!
//! ```text
//! 1
//! 00:00:01,000 --> 00:00:03,500
//! First line
//! <i>second line</i>
//! ```
//!
//! Real files bend the rules, so the parser is lenient: the counter is
//! optional, `.` works as well as `,`, coordinates after the times are
//! ignored, and a block is anything up to the next blank line.

use crate::{Cue, markup, parse_time};

/// The times of a `start --> end` line.
pub(crate) fn timing(line: &str) -> Option<(std::time::Duration, std::time::Duration)> {
    let (a, b) = line.split_once("-->")?;
    let end = b.split_whitespace().next()?;
    Some((parse_time(a)?, parse_time(end)?))
}

pub(crate) fn parse(text: &str) -> Vec<Cue> {
    let mut cues = Vec::new();
    let mut lines = text.lines().map(str::trim_end).peekable();
    while let Some(line) = lines.next() {
        let Some((start, end)) = timing(line) else {
            continue;
        };
        let mut body = Vec::new();
        while let Some(&l) = lines.peek() {
            if l.trim().is_empty() {
                break;
            }
            // A missing blank line before the next cue.
            if timing(l).is_some() {
                break;
            }
            body.push(l);
            lines.next();
        }
        // The counter of the next block was taken as text.
        if body.len() > 1
            && body
                .last()
                .is_some_and(|l| l.trim().bytes().all(|b| b.is_ascii_digit()))
            && lines.peek().is_some_and(|l| timing(l).is_some())
        {
            body.pop();
        }
        let (text, placement) = markup::subrip(&body.join("\n"));
        let mut cue = Cue::new(start, end, text);
        cue.placement = placement;
        cues.push(cue);
    }
    cues
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn blocks_with_and_without_rules() {
        let srt = "1\r\n00:00:01,000 --> 00:00:02,500\r\nHello\r\n<i>there</i>\r\n\r\n\
                   2\n00:00:03.000 --> 00:00:04.000 X1:10 X2:20\nSecond\n3\n00:00:05,000 --> 00:00:06,000\nThird\n";
        let cues = parse(srt);
        assert_eq!(cues.len(), 3);
        assert_eq!(cues[0].start, Duration::from_secs(1));
        assert_eq!(cues[0].end, Duration::from_millis(2500));
        assert_eq!(cues[0].text.to_plain(), "Hello\nthere");
        assert_eq!(cues[1].text.to_plain(), "Second");
        assert_eq!(cues[2].text.to_plain(), "Third");
    }
}
