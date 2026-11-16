use std::ops::Range;

/// One `<<<<<<<` … `>>>>>>>` block, as byte ranges into the parsed text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictRegion {
    /// From the `<<<<<<<` line through the line ending after `>>>>>>>`.
    pub range: Range<usize>,
    pub ours: Range<usize>,
    /// The diff3 `|||||||` section; every choice ignores it.
    pub base: Option<Range<usize>>,
    pub theirs: Range<usize>,
    pub ours_label: String,
    pub theirs_label: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictChoice {
    Ours,
    Theirs,
    Both,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ConflictMarkerError {
    #[error("A conflict starting on line {0} isn't closed with >>>>>>>.")]
    Unterminated(usize),
    #[error("A conflict starting on line {0} has no ======= separator.")]
    MissingSeparator(usize),
    #[error("Line {0} starts a conflict inside another conflict.")]
    Nested(usize),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Marker {
    Start,
    Base,
    Separator,
    End,
}

fn marker(line: &str) -> Option<Marker> {
    let kind = match line.as_bytes().first()? {
        b'<' => Marker::Start,
        b'|' => Marker::Base,
        b'=' => Marker::Separator,
        b'>' => Marker::End,
        _ => return None,
    };
    let bytes = line.as_bytes();
    let first = bytes[0];
    if bytes.len() < 7 || bytes[..7].iter().any(|byte| *byte != first) {
        return None;
    }
    match bytes.get(7) {
        None | Some(b'\n' | b' ' | b'\r') => Some(kind),
        Some(_) => None,
    }
}

fn label(line: &str) -> String {
    line[7..].trim().to_string()
}

enum Section {
    Ours,
    Base { base_start: usize },
    Theirs { theirs_start: usize },
}

struct OpenBlock {
    line_number: usize,
    start: usize,
    ours_label: String,
    ours: Range<usize>,
    base: Option<Range<usize>>,
    section: Section,
}

pub fn parse_conflict_markers(text: &str) -> Result<Vec<ConflictRegion>, ConflictMarkerError> {
    let mut regions = Vec::new();
    let mut open: Option<OpenBlock> = None;
    let mut offset = 0;
    for (index, line) in text.split_inclusive('\n').enumerate() {
        let line_number = index + 1;
        let line_start = offset;
        let line_end = offset + line.len();
        offset = line_end;
        let Some(kind) = marker(line) else {
            continue;
        };
        match (kind, open.as_mut()) {
            (Marker::Start, None) => {
                open = Some(OpenBlock {
                    line_number,
                    start: line_start,
                    ours_label: label(line),
                    ours: line_end..line_end,
                    base: None,
                    section: Section::Ours,
                });
            }
            (Marker::Start, Some(_)) => return Err(ConflictMarkerError::Nested(line_number)),
            (Marker::Base, Some(block)) if matches!(block.section, Section::Ours) => {
                block.ours.end = line_start;
                block.section = Section::Base {
                    base_start: line_end,
                };
            }
            (Marker::Separator, Some(block)) => match block.section {
                Section::Ours => {
                    block.ours.end = line_start;
                    block.section = Section::Theirs {
                        theirs_start: line_end,
                    };
                }
                Section::Base { base_start } => {
                    block.base = Some(base_start..line_start);
                    block.section = Section::Theirs {
                        theirs_start: line_end,
                    };
                }
                Section::Theirs { .. } => {}
            },
            (Marker::End, Some(block)) => {
                let Section::Theirs { theirs_start } = block.section else {
                    return Err(ConflictMarkerError::MissingSeparator(block.line_number));
                };
                if let Some(block) = open.take() {
                    regions.push(ConflictRegion {
                        range: block.start..line_end,
                        ours: block.ours,
                        base: block.base,
                        theirs: theirs_start..line_start,
                        ours_label: block.ours_label,
                        theirs_label: label(line),
                    });
                }
            }
            _ => {}
        }
    }
    match open {
        Some(block) => Err(ConflictMarkerError::Unterminated(block.line_number)),
        None => Ok(regions),
    }
}

/// The text that replaces `region.range` when resolving it with `choice`.
pub fn conflict_replacement(text: &str, region: &ConflictRegion, choice: ConflictChoice) -> String {
    let ours = &text[region.ours.clone()];
    let theirs = &text[region.theirs.clone()];
    match choice {
        ConflictChoice::Ours => ours.to_string(),
        ConflictChoice::Theirs => theirs.to_string(),
        ConflictChoice::Both => {
            let mut both = String::with_capacity(ours.len() + theirs.len() + 1);
            both.push_str(ours);
            if !ours.is_empty() && !ours.ends_with('\n') {
                both.push('\n');
            }
            both.push_str(theirs);
            both
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn section<'a>(text: &'a str, range: &Range<usize>) -> &'a str {
        &text[range.clone()]
    }

    #[test]
    fn parses_two_labeled_blocks() {
        let text = "start\n<<<<<<< HEAD\nours one\n=======\ntheirs one\n>>>>>>> feature\nmiddle\n<<<<<<< HEAD\n=======\ntheirs two\nmore\n>>>>>>> feature\nend\n";
        let regions = parse_conflict_markers(text).unwrap();
        assert_eq!(regions.len(), 2);

        let first = &regions[0];
        assert_eq!(
            section(text, &first.range),
            "<<<<<<< HEAD\nours one\n=======\ntheirs one\n>>>>>>> feature\n"
        );
        assert_eq!(section(text, &first.ours), "ours one\n");
        assert_eq!(section(text, &first.theirs), "theirs one\n");
        assert_eq!(first.base, None);
        assert_eq!(first.ours_label, "HEAD");
        assert_eq!(first.theirs_label, "feature");

        let second = &regions[1];
        assert_eq!(section(text, &second.ours), "");
        assert_eq!(section(text, &second.theirs), "theirs two\nmore\n");
        assert_eq!(&text[second.range.end..], "end\n");
    }

    #[test]
    fn diff3_base_is_separate_from_both_sides() {
        let text = "<<<<<<< ours\nmine\n||||||| base\noriginal\n=======\nyours\n>>>>>>> theirs";
        let regions = parse_conflict_markers(text).unwrap();
        assert_eq!(regions.len(), 1);
        let region = &regions[0];
        assert_eq!(region.range, 0..text.len());
        assert_eq!(section(text, &region.ours), "mine\n");
        assert_eq!(
            region.base.as_ref().map(|base| section(text, base)),
            Some("original\n")
        );
        assert_eq!(section(text, &region.theirs), "yours\n");
        assert_eq!(
            conflict_replacement(text, region, ConflictChoice::Both),
            "mine\nyours\n"
        );
    }

    #[test]
    fn markers_outside_a_block_are_text() {
        let text = "Title\n=======\n\n>>>>>>> not a marker\n|||||||\n<<<<<<<< eight\n";
        assert_eq!(parse_conflict_markers(text).unwrap(), Vec::new());
    }

    #[test]
    fn crlf_markers_are_recognized() {
        let text = "<<<<<<< HEAD\r\nours\r\n=======\r\ntheirs\r\n>>>>>>> other\r\n";
        let regions = parse_conflict_markers(text).unwrap();
        assert_eq!(regions[0].ours_label, "HEAD");
        assert_eq!(regions[0].theirs_label, "other");
        assert_eq!(section(text, &regions[0].ours), "ours\r\n");
    }

    #[test]
    fn reports_marker_errors_with_line_numbers() {
        assert_eq!(
            parse_conflict_markers("a\n<<<<<<< HEAD\nours\n=======\n"),
            Err(ConflictMarkerError::Unterminated(2))
        );
        assert_eq!(
            parse_conflict_markers("<<<<<<< HEAD\nours\n<<<<<<< again\n"),
            Err(ConflictMarkerError::Nested(3))
        );
        assert_eq!(
            parse_conflict_markers("x\ny\n<<<<<<< HEAD\nours\n>>>>>>> other\n"),
            Err(ConflictMarkerError::MissingSeparator(3))
        );
    }

    #[test]
    fn replacements_pick_the_chosen_sides() {
        let text = "<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> other\n";
        let region = &parse_conflict_markers(text).unwrap()[0];
        assert_eq!(
            conflict_replacement(text, region, ConflictChoice::Ours),
            "ours\n"
        );
        assert_eq!(
            conflict_replacement(text, region, ConflictChoice::Theirs),
            "theirs\n"
        );
        assert_eq!(
            conflict_replacement(text, region, ConflictChoice::Both),
            "ours\ntheirs\n"
        );
    }

    #[test]
    fn both_separates_ours_without_a_final_newline() {
        let text = "ab";
        let region = ConflictRegion {
            range: 0..2,
            ours: 0..1,
            base: None,
            theirs: 1..2,
            ours_label: String::new(),
            theirs_label: String::new(),
        };
        assert_eq!(
            conflict_replacement(text, &region, ConflictChoice::Both),
            "a\nb"
        );
        let empty_ours = ConflictRegion {
            ours: 0..0,
            ..region
        };
        assert_eq!(
            conflict_replacement(text, &empty_ours, ConflictChoice::Both),
            "b"
        );
    }
}
