//! Vim-style (evil) editing commands, motions, visual modes, and operator-pending engine.
//!
//! Designed as a self-contained module to keep upstream Helix rebases clean and minimal.

use super::*;
use helix_core::{
    chars::{categorize_char, char_is_line_ending, CharCategory},
    graphemes::{
        next_grapheme_boundary, nth_next_grapheme_boundary, nth_prev_grapheme_boundary,
        prev_grapheme_boundary,
    },
    line_ending::{get_line_ending_of_str, line_end_char_index},
    movement::Direction,
    textobject,
};
use helix_view::{
    document::Mode,
    editor::{ExplorerPosition, VimFindMotion, VisualMode},
    graphics::Rect,
    info::Info,
    input::KeyEvent,
    keyboard::{KeyCode, KeyModifiers},
    Align,
};

/// Operator waiting for a motion or text object in Vim normal mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VimOperator {
    Delete,
    Change,
    Yank,
    Indent,
    Unindent,
    Format,
    Lowercase,
    Uppercase,
    ToggleCase,
    Comment,
}

impl VimOperator {
    fn title(self) -> &'static str {
        match self {
            Self::Delete => "Delete (d)",
            Self::Change => "Change (c)",
            Self::Yank => "Yank (y)",
            Self::Indent => "Indent (>)",
            Self::Unindent => "Unindent (<)",
            Self::Format => "Format (=)",
            Self::Lowercase => "Lowercase (gu)",
            Self::Uppercase => "Uppercase (gU)",
            Self::ToggleCase => "Toggle case (g~)",
            Self::Comment => "Toggle comment (gc)",
        }
    }

    fn is_self_double(self, key: KeyEvent) -> bool {
        matches!(
            (self, key.code, key.modifiers),
            (Self::Delete, KeyCode::Char('d'), KeyModifiers::NONE)
                | (Self::Change, KeyCode::Char('c'), KeyModifiers::NONE)
                | (Self::Yank, KeyCode::Char('y'), KeyModifiers::NONE)
                | (Self::Indent, KeyCode::Char('>'), _)
                | (Self::Unindent, KeyCode::Char('<'), _)
                | (Self::Format, KeyCode::Char('='), _)
                | (Self::Lowercase, KeyCode::Char('u'), KeyModifiers::NONE)
                | (Self::Uppercase, KeyCode::Char('U'), _)
                | (Self::ToggleCase, KeyCode::Char('~'), _)
                | (Self::Comment, KeyCode::Char('c'), KeyModifiers::NONE)
        )
    }
}

// ============================================================================
// Core text/cursor helpers (exact Vim line/word/range semantics)
// ============================================================================

/// Last real line index (ignoring ropey's empty trailing line after final `\n`).
#[inline]
fn last_real_line(text: RopeSlice) -> usize {
    let lines = text.len_lines();
    if lines > 1 && text.line(lines - 1).len_chars() == 0 {
        lines - 2
    } else {
        lines.saturating_sub(1)
    }
}

/// Returns the char index of the start of `line`.
#[inline]
fn line_start(text: RopeSlice, line: usize) -> usize {
    text.line_to_char(line.min(text.len_lines().saturating_sub(1)))
}

/// Returns the char index immediately after the line ending of `line` (or EOF).
#[inline]
fn line_end_with_newline(text: RopeSlice, line: usize) -> usize {
    let last_line = text.len_lines().saturating_sub(1);
    if line >= last_line {
        text.len_chars()
    } else {
        text.line_to_char(line + 1)
    }
}

/// Returns the char index of the last non-line-ending character on `line`,
/// or `line_start` if the line is empty.
fn line_last_char(text: RopeSlice, line: usize) -> usize {
    let start = line_start(text, line);
    let end = line_end_char_index(&text, line);
    if end > start {
        prev_grapheme_boundary(text, end)
    } else {
        start
    }
}

/// Returns the char index of the first non-whitespace character on `line`,
/// or `line_last_char` if the line is all whitespace.
fn line_first_non_blank(text: RopeSlice, line: usize) -> usize {
    let start = line_start(text, line);
    let end = line_end_char_index(&text, line);
    let mut pos = start;
    while pos < end {
        let ch = text.char(pos);
        if !ch.is_whitespace() {
            return pos;
        }
        pos += 1;
    }
    line_last_char(text, line)
}

/// Clamp `pos` so that in Vim normal mode the cursor sits on a valid non-newline
/// character of its line (or on column 0 for an empty line).
pub(crate) fn clamp_normal_pos(text: RopeSlice, pos: usize) -> usize {
    if text.len_chars() == 0 {
        return 0;
    }
    let pos = pos.min(text.len_chars().saturating_sub(1));
    let line = text.char_to_line(pos);
    let start = line_start(text, line);
    let end = line_end_char_index(&text, line);
    if end == start {
        start
    } else if pos >= end {
        prev_grapheme_boundary(text, end)
    } else {
        pos
    }
}

/// Collapse all selections to 1-char normal-mode cursors clamped off newlines.
pub(crate) fn collapse_to_vim_cursor(doc: &mut Document, view_id: ViewId) {
    let text = doc.text().slice(..);
    let sel = doc.selection(view_id).clone().transform(|range| {
        let pos = clamp_normal_pos(text, range.cursor(text));
        Range::point(pos)
    });
    doc.set_selection(view_id, sel);
}

/// Update `range` according to current mode (Normal, Visual Char, Visual Line).
fn apply_target_pos(
    text: RopeSlice,
    range: Range,
    target: usize,
    mode: Mode,
    visual_mode: VisualMode,
) -> Range {
    match mode {
        Mode::Select if visual_mode == VisualMode::Line => {
            let (anchor_line, _) = visual_line_endpoints(text, range);
            let target_line = text.char_to_line(target.min(text.len_chars()));
            make_visual_line_range(text, anchor_line, target_line)
        }
        Mode::Select => range.put_cursor(text, target, true),
        _ => Range::point(clamp_normal_pos(text, target)),
    }
}

/// Extract `(anchor_line, head_line)` from a Visual Line range.
fn visual_line_endpoints(text: RopeSlice, range: Range) -> (usize, usize) {
    if text.len_chars() == 0 {
        return (0, 0);
    }
    if range.direction() == Direction::Forward {
        let anchor_line = text.char_to_line(range.anchor.min(text.len_chars()));
        let head_pos = if range.head > range.anchor {
            prev_grapheme_boundary(text, range.head).max(range.anchor)
        } else {
            range.head
        };
        let head_line = text.char_to_line(head_pos.min(text.len_chars()));
        (anchor_line, head_line)
    } else {
        let anchor_pos = prev_grapheme_boundary(text, range.anchor).max(range.head);
        let anchor_line = text.char_to_line(anchor_pos.min(text.len_chars()));
        let head_line = text.char_to_line(range.head.min(text.len_chars()));
        (anchor_line, head_line)
    }
}

/// Construct a full-line range from `anchor_line` to `head_line` (inclusive).
fn make_visual_line_range(text: RopeSlice, anchor_line: usize, head_line: usize) -> Range {
    let last_line = last_real_line(text);
    let anchor_line = anchor_line.min(last_line);
    let head_line = head_line.min(last_line);
    if head_line >= anchor_line {
        Range::new(
            line_start(text, anchor_line),
            line_end_with_newline(text, head_line),
        )
    } else {
        Range::new(
            line_end_with_newline(text, anchor_line),
            line_start(text, head_line),
        )
    }
}

/// Classify a char for Vim `w`/`e`/`b` (small word) or `W`/`E`/`B` (WORD).
#[inline]
fn vim_word_class(ch: char, long_word: bool) -> u8 {
    if char_is_line_ending(ch) {
        0 // newline
    } else if ch.is_whitespace() {
        1 // horizontal whitespace
    } else if long_word {
        2 // any non-whitespace
    } else {
        match categorize_char(ch) {
            CharCategory::Word => 2,
            CharCategory::Punctuation | CharCategory::Unknown => 3,
            _ => 1,
        }
    }
}

/// Compute Vim `w` / `W` destination char index.
/// If `for_operator` is true and the last word ends before a newline, stop at end of line
/// (matches Vim's `dw` behavior so `dw` on last word of line doesn't eat the newline!).
fn vim_next_word_start_pos(
    text: RopeSlice,
    mut pos: usize,
    count: usize,
    long_word: bool,
    for_operator: bool,
) -> usize {
    let len = text.len_chars();
    if len == 0 {
        return 0;
    }

    for step in 0..count {
        if pos >= len {
            break;
        }
        let is_last = step + 1 == count;
        let start_line = text.char_to_line(pos);
        let cur_class = vim_word_class(text.char(pos), long_word);

        // Skip current word class (if on a word/punct)
        if cur_class >= 2 {
            while pos < len && vim_word_class(text.char(pos), long_word) == cur_class {
                pos += 1;
            }
        }

        // Skip whitespace (and line endings)
        let mut crossed_newline = false;
        while pos < len {
            let ch = text.char(pos);
            let cls = vim_word_class(ch, long_word);
            if cls == 1 {
                pos += 1;
            } else if cls == 0 {
                if for_operator && is_last && !crossed_newline && text.char_to_line(pos) == start_line
                {
                    // In Vim, `dw` on the last word of a line stops at the line ending
                    // instead of joining the next line.
                    return line_end_char_index(&text, start_line);
                }
                crossed_newline = true;
                // Advance past the newline (handle \r\n as single line ending)
                pos = next_grapheme_boundary(text, pos);
                // Vim stops on empty lines during `w`!
                if !for_operator && pos < len && char_is_line_ending(text.char(pos)) {
                    break;
                }
            } else {
                break;
            }
        }
    }

    if for_operator {
        pos.min(len)
    } else {
        clamp_normal_pos(text, pos)
    }
}

/// Compute Vim `e` / `E` destination char index (inclusive last char of word).
fn vim_next_word_end_pos(text: RopeSlice, mut pos: usize, count: usize, long_word: bool) -> usize {
    let len = text.len_chars();
    if len == 0 {
        return 0;
    }
    let last_valid = len.saturating_sub(1);

    for _ in 0..count {
        if pos >= last_valid {
            break;
        }
        // Always advance at least 1 char from current position
        pos += 1;
        // Skip whitespace and newlines
        while pos < len && vim_word_class(text.char(pos), long_word) <= 1 {
            pos += 1;
        }
        if pos >= len {
            return clamp_normal_pos(text, last_valid);
        }
        let word_cls = vim_word_class(text.char(pos), long_word);
        while pos + 1 < len && vim_word_class(text.char(pos + 1), long_word) == word_cls {
            pos += 1;
        }
    }

    clamp_normal_pos(text, pos)
}

/// Compute Vim `b` / `B` destination char index (start of previous word).
fn vim_prev_word_start_pos(text: RopeSlice, mut pos: usize, count: usize, long_word: bool) -> usize {
    if text.len_chars() == 0 {
        return 0;
    }
    pos = pos.min(text.len_chars().saturating_sub(1));

    for _ in 0..count {
        if pos == 0 {
            break;
        }
        pos -= 1;
        // Skip whitespace/newlines backward
        while pos > 0 && vim_word_class(text.char(pos), long_word) <= 1 {
            // Stop on empty lines if moving backward
            if char_is_line_ending(text.char(pos)) {
                let line = text.char_to_line(pos);
                if line_start(text, line) == line_end_char_index(&text, line) {
                    // Check if previous line is also empty
                    if pos > 0 && char_is_line_ending(text.char(pos - 1)) {
                        return line_start(text, line);
                    }
                }
            }
            pos -= 1;
        }
        let word_cls = vim_word_class(text.char(pos), long_word);
        if word_cls >= 2 {
            while pos > 0 && vim_word_class(text.char(pos - 1), long_word) == word_cls {
                pos -= 1;
            }
        }
    }

    clamp_normal_pos(text, pos)
}

/// Compute Vim `ge` / `gE` destination char index (end of previous word).
fn vim_prev_word_end_pos(text: RopeSlice, mut pos: usize, count: usize, long_word: bool) -> usize {
    if text.len_chars() == 0 {
        return 0;
    }
    pos = pos.min(text.len_chars().saturating_sub(1));

    for _ in 0..count {
        if pos == 0 {
            break;
        }
        let cur_cls = vim_word_class(text.char(pos), long_word);
        if cur_cls >= 2 {
            while pos > 0 && vim_word_class(text.char(pos), long_word) == cur_cls {
                pos -= 1;
            }
        } else {
            pos -= 1;
        }
        while pos > 0 && vim_word_class(text.char(pos), long_word) <= 1 {
            pos -= 1;
        }
    }

    clamp_normal_pos(text, pos)
}

/// Find `target` character on the current line only (Vim `f`/`F`/`t`/`T`).
fn vim_find_char_on_line(
    text: RopeSlice,
    pos: usize,
    target: char,
    forward: bool,
    inclusive: bool,
    count: usize,
) -> Option<usize> {
    if text.len_chars() == 0 {
        return None;
    }
    let pos = pos.min(text.len_chars().saturating_sub(1));
    let line = text.char_to_line(pos);
    let start = line_start(text, line);
    let end = line_end_char_index(&text, line);

    let mut remaining = count;
    if forward {
        // For `t`, if we are already immediately before target and repeating, skip the char right after us
        let mut idx = next_grapheme_boundary(text, pos);
        if !inclusive && idx < end && text.char(idx) == target {
            idx = next_grapheme_boundary(text, idx);
        }
        while idx < end {
            if text.char(idx) == target {
                remaining -= 1;
                if remaining == 0 {
                    return if inclusive {
                        Some(idx)
                    } else {
                        Some(prev_grapheme_boundary(text, idx))
                    };
                }
            }
            idx = next_grapheme_boundary(text, idx);
        }
    } else {
        if pos <= start {
            return None;
        }
        let mut idx = prev_grapheme_boundary(text, pos);
        if !inclusive && idx > start && text.char(idx) == target {
            idx = prev_grapheme_boundary(text, idx);
        }
        loop {
            if text.char(idx) == target {
                remaining -= 1;
                if remaining == 0 {
                    return if inclusive {
                        Some(idx)
                    } else {
                        Some(next_grapheme_boundary(text, idx))
                    };
                }
            }
            if idx <= start {
                break;
            }
            idx = prev_grapheme_boundary(text, idx);
        }
    }
    None
}

/// Find matching bracket position (scanning forward on current line if cursor isn't on one, like Vim `%`).
fn vim_find_matching_bracket(doc: &Document, pos: usize) -> Option<usize> {
    let text = doc.text().slice(..);
    if text.len_chars() == 0 {
        return None;
    }
    let pos = pos.min(text.len_chars().saturating_sub(1));
    let line = text.char_to_line(pos);
    let end = line_end_char_index(&text, line);

    // Check cursor position first, then scan forward on current line for a bracket.
    let mut scan = pos;
    let is_bracket = |c: char| matches!(c, '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>');
    if !is_bracket(text.char(scan)) {
        while scan < end && !is_bracket(text.char(scan)) {
            scan += 1;
        }
        if scan >= end {
            return None;
        }
    }

    doc.syntax()
        .and_then(|syntax| match_brackets::find_matching_bracket(syntax, text, scan))
        .or_else(|| match_brackets::find_matching_bracket_plaintext(text, scan))
}

/// Find previous or next paragraph boundary (blank line) as in Vim `{` and `}`.
fn vim_paragraph_pos(text: RopeSlice, pos: usize, forward: bool, count: usize) -> usize {
    let total_lines = text.len_lines();
    if total_lines == 0 {
        return 0;
    }
    let mut line = text.char_to_line(pos.min(text.len_chars()));
    let is_blank = |l: usize| -> bool {
        let s = line_start(text, l);
        let e = line_end_char_index(&text, l);
        (s..e).all(|i| text.char(i).is_whitespace())
    };

    for _ in 0..count {
        if forward {
            if line + 1 >= total_lines {
                return line_last_char(text, total_lines - 1);
            }
            // Skip leading blank lines
            while line + 1 < total_lines && is_blank(line) {
                line += 1;
            }
            // Skip non-blank lines until a blank line
            while line + 1 < total_lines && !is_blank(line) {
                line += 1;
            }
        } else {
            if line == 0 {
                return 0;
            }
            line -= 1;
            while line > 0 && is_blank(line) {
                line -= 1;
            }
            while line > 0 && !is_blank(line) {
                line -= 1;
            }
        }
    }

    line_start(text, line)
}

// ============================================================================
// Vim Basic Motions (Normal + Visual + Visual Line + Visual Block)
// ============================================================================

/// Helper to build visual-block multi-line column selection.
fn update_visual_block(
    doc: &mut Document,
    view_id: ViewId,
    delta_row: isize,
    delta_col: isize,
    override_col: Option<usize>,
) {
    let text = doc.text().slice(..);
    if text.len_chars() == 0 {
        return;
    }
    let sel = doc.selection(view_id);
    // Determine anchor corner and head corner from existing block ranges
    let first = sel.ranges().first().copied().unwrap_or(Range::point(0));
    let last = sel.ranges().last().copied().unwrap_or(first);
    let primary = sel.primary();
    let is_down = primary == last || sel.len() == 1;

    let first_line = text.char_to_line(first.from());
    let last_line = text.char_to_line(last.from());
    let (anchor_line, mut head_line) = if is_down {
        (first_line, last_line)
    } else {
        (last_line, first_line)
    };

    let anchor_col = primary.anchor.saturating_sub(line_start(text, text.char_to_line(primary.anchor)));
    let cur_head_pos = primary.cursor(text);
    let mut head_col = cur_head_pos.saturating_sub(line_start(text, text.char_to_line(cur_head_pos)));

    head_line = (head_line as isize + delta_row).clamp(0, text.len_lines().saturating_sub(1) as isize) as usize;
    head_col = if let Some(col) = override_col {
        col
    } else {
        (head_col as isize + delta_col).max(0) as usize
    };

    let min_line = anchor_line.min(head_line);
    let max_line = anchor_line.max(head_line);
    let mut ranges = SmallVec::new();
    let mut primary_idx = 0;

    for l in min_line..=max_line {
        let ls = line_start(text, l);
        let le = line_end_char_index(&text, l);
        let line_len = le.saturating_sub(ls);
        if line_len == 0 && anchor_col > 0 && head_col > 0 {
            continue;
        }
        let a = ls + anchor_col.min(line_len.saturating_sub(1));
        let h = ls + head_col.min(line_len.saturating_sub(1));
        let range = if h >= a {
            Range::new(a, next_grapheme_boundary(text, h).min(le.max(ls)))
        } else {
            Range::new(next_grapheme_boundary(text, a).min(le.max(ls)), h)
        };
        if l == head_line {
            primary_idx = ranges.len();
        }
        ranges.push(range);
    }

    if ranges.is_empty() {
        ranges.push(Range::point(line_start(text, head_line)));
        primary_idx = 0;
    }

    doc.set_selection(view_id, Selection::new(ranges, primary_idx));
}

pub(crate) fn vim_move_char_left(cx: &mut Context) {
    let count = cx.count();
    let mode = cx.editor.mode();
    let visual = cx.editor.visual_mode;
    let (view, doc) = current!(cx.editor);
    if mode == Mode::Select && visual == VisualMode::Block {
        update_visual_block(doc, view.id, 0, -(count as isize), None);
        return;
    }
    let text = doc.text().slice(..);
    let sel = doc.selection(view.id).clone().transform(|range| {
        let pos = range.cursor(text);
        let start = line_start(text, text.char_to_line(pos));
        let new_pos = nth_prev_grapheme_boundary(text, pos, count).max(start);
        apply_target_pos(text, range, new_pos, mode, visual)
    });
    doc.set_selection(view.id, sel);
}

pub(crate) fn vim_move_char_right(cx: &mut Context) {
    let count = cx.count();
    let mode = cx.editor.mode();
    let visual = cx.editor.visual_mode;
    let (view, doc) = current!(cx.editor);
    if mode == Mode::Select && visual == VisualMode::Block {
        update_visual_block(doc, view.id, 0, count as isize, None);
        return;
    }
    let text = doc.text().slice(..);
    let sel = doc.selection(view.id).clone().transform(|range| {
        let pos = range.cursor(text);
        let line = text.char_to_line(pos);
        let max_pos = line_last_char(text, line);
        let new_pos = nth_next_grapheme_boundary(text, pos, count).min(max_pos);
        apply_target_pos(text, range, new_pos, mode, visual)
    });
    doc.set_selection(view.id, sel);
}

fn vim_move_vertical_impl(cx: &mut Context, dir: Direction) {
    let count = cx.count();
    let mode = cx.editor.mode();
    let visual = cx.editor.visual_mode;
    let (view, doc) = current!(cx.editor);

    if mode == Mode::Select && visual == VisualMode::Block {
        let delta = match dir {
            Direction::Forward => count as isize,
            Direction::Backward => -(count as isize),
        };
        update_visual_block(doc, view.id, delta, 0, None);
        return;
    }

    let text = doc.text().slice(..);
    if mode == Mode::Select && visual == VisualMode::Line {
        let last_line = last_real_line(text);
        let sel = doc.selection(view.id).clone().transform(|range| {
            let (anchor_line, head_line) = visual_line_endpoints(text, range);
            let new_head_line = match dir {
                Direction::Forward => head_line.saturating_add(count).min(last_line),
                Direction::Backward => head_line.saturating_sub(count),
            };
            make_visual_line_range(text, anchor_line, new_head_line)
        });
        doc.set_selection(view.id, sel);
        return;
    }

    let behaviour = if mode == Mode::Select {
        Movement::Extend
    } else {
        Movement::Move
    };
    let sel = {
        let text = doc.text().slice(..);
        let text_fmt = doc.text_format(view.inner_width(doc), None);
        let mut annotations = view.text_annotations(doc, None);
        doc.selection(view.id).clone().transform(|range| {
            let mut r = move_vertically_visual(
                text,
                range,
                dir,
                count,
                behaviour,
                &text_fmt,
                &mut annotations,
            );
            if mode == Mode::Normal {
                let old_vis = r.old_visual_position;
                let clamped = clamp_normal_pos(text, r.cursor(text));
                r = Range::point(clamped);
                r.old_visual_position = old_vis;
            }
            r
        })
    };
    doc.set_selection(view.id, sel);
}

pub(crate) fn vim_move_line_down(cx: &mut Context) {
    vim_move_vertical_impl(cx, Direction::Forward);
}

pub(crate) fn vim_move_line_up(cx: &mut Context) {
    vim_move_vertical_impl(cx, Direction::Backward);
}

fn vim_word_motion_impl(
    cx: &mut Context,
    f: fn(RopeSlice, usize, usize, bool) -> usize,
    long_word: bool,
) {
    let count = cx.count();
    let mode = cx.editor.mode();
    let visual = cx.editor.visual_mode;
    let (view, doc) = current!(cx.editor);
    let text = doc.text().slice(..);
    let sel = doc.selection(view.id).clone().transform(|range| {
        let pos = range.cursor(text);
        let target = f(text, pos, count, long_word);
        apply_target_pos(text, range, target, mode, visual)
    });
    doc.set_selection(view.id, sel);
}

pub(crate) fn vim_move_next_word_start(cx: &mut Context) {
    vim_word_motion_impl(
        cx,
        |text, pos, count, long_word| vim_next_word_start_pos(text, pos, count, long_word, false),
        false,
    );
}

pub(crate) fn vim_move_next_long_word_start(cx: &mut Context) {
    vim_word_motion_impl(
        cx,
        |text, pos, count, long_word| vim_next_word_start_pos(text, pos, count, long_word, false),
        true,
    );
}

pub(crate) fn vim_move_next_word_end(cx: &mut Context) {
    vim_word_motion_impl(cx, vim_next_word_end_pos, false);
}

pub(crate) fn vim_move_next_long_word_end(cx: &mut Context) {
    vim_word_motion_impl(cx, vim_next_word_end_pos, true);
}

pub(crate) fn vim_move_prev_word_start(cx: &mut Context) {
    vim_word_motion_impl(cx, vim_prev_word_start_pos, false);
}

pub(crate) fn vim_move_prev_long_word_start(cx: &mut Context) {
    vim_word_motion_impl(cx, vim_prev_word_start_pos, true);
}

pub(crate) fn vim_move_prev_word_end(cx: &mut Context) {
    vim_word_motion_impl(cx, vim_prev_word_end_pos, false);
}

pub(crate) fn vim_move_prev_long_word_end(cx: &mut Context) {
    vim_word_motion_impl(cx, vim_prev_word_end_pos, true);
}

pub(crate) fn vim_goto_line_start(cx: &mut Context) {
    let mode = cx.editor.mode();
    let visual = cx.editor.visual_mode;
    let (view, doc) = current!(cx.editor);
    if mode == Mode::Select && visual == VisualMode::Block {
        update_visual_block(doc, view.id, 0, 0, Some(0));
        return;
    }
    let text = doc.text().slice(..);
    let sel = doc.selection(view.id).clone().transform(|range| {
        let line = text.char_to_line(range.cursor(text));
        apply_target_pos(text, range, line_start(text, line), mode, visual)
    });
    doc.set_selection(view.id, sel);
}

pub(crate) fn vim_goto_first_nonwhitespace(cx: &mut Context) {
    let mode = cx.editor.mode();
    let visual = cx.editor.visual_mode;
    let (view, doc) = current!(cx.editor);
    let text = doc.text().slice(..);
    let sel = doc.selection(view.id).clone().transform(|range| {
        let line = text.char_to_line(range.cursor(text));
        apply_target_pos(text, range, line_first_non_blank(text, line), mode, visual)
    });
    doc.set_selection(view.id, sel);
}

pub(crate) fn vim_goto_line_end(cx: &mut Context) {
    let count = cx.count();
    let mode = cx.editor.mode();
    let visual = cx.editor.visual_mode;
    let (view, doc) = current!(cx.editor);
    let text = doc.text().slice(..);
    if mode == Mode::Select && visual == VisualMode::Block {
        let line = text.char_to_line(doc.selection(view.id).primary().cursor(text));
        let col = line_end_char_index(&text, line).saturating_sub(line_start(text, line));
        update_visual_block(doc, view.id, 0, 0, Some(col));
        return;
    }
    let last_line = text.len_lines().saturating_sub(1);
    let sel = doc.selection(view.id).clone().transform(|range| {
        let line = (text.char_to_line(range.cursor(text)) + count.saturating_sub(1)).min(last_line);
        apply_target_pos(text, range, line_last_char(text, line), mode, visual)
    });
    doc.set_selection(view.id, sel);
}

pub(crate) fn vim_goto_file_start(cx: &mut Context) {
    let count = cx.count;
    let mode = cx.editor.mode();
    let visual = cx.editor.visual_mode;
    let (view, doc) = current!(cx.editor);
    push_jump(view, doc);
    let text = doc.text().slice(..);
    let target_line = count
        .map(|n| n.get().saturating_sub(1))
        .unwrap_or(0)
        .min(text.len_lines().saturating_sub(1));
    let target = line_first_non_blank(text, target_line);
    let sel = doc
        .selection(view.id)
        .clone()
        .transform(|range| apply_target_pos(text, range, target, mode, visual));
    doc.set_selection(view.id, sel);
}

pub(crate) fn vim_goto_last_line(cx: &mut Context) {
    let count = cx.count;
    let mode = cx.editor.mode();
    let visual = cx.editor.visual_mode;
    let (view, doc) = current!(cx.editor);
    push_jump(view, doc);
    let text = doc.text().slice(..);
    let last_line = last_real_line(text);
    let target_line = count
        .map(|n| n.get().saturating_sub(1).min(last_line))
        .unwrap_or(last_line);
    let target = line_first_non_blank(text, target_line);
    let sel = doc
        .selection(view.id)
        .clone()
        .transform(|range| apply_target_pos(text, range, target, mode, visual));
    doc.set_selection(view.id, sel);
}

fn vim_find_char_cmd(cx: &mut Context, forward: bool, inclusive: bool) {
    let count = cx.count();
    cx.on_next_key(move |cx, event| {
        let Some(ch) = event.char() else {
            return;
        };
        cx.editor.vim_find_motion = Some(VimFindMotion {
            ch,
            forward,
            inclusive,
        });
        apply_vim_find_motion(cx, ch, forward, inclusive, count);
    });
}

fn apply_vim_find_motion(
    cx: &mut Context,
    ch: char,
    forward: bool,
    inclusive: bool,
    count: usize,
) {
    let mode = cx.editor.mode();
    let visual = cx.editor.visual_mode;
    let (view, doc) = current!(cx.editor);
    let text = doc.text().slice(..);
    let sel = doc.selection(view.id).clone().transform(|range| {
        let pos = range.cursor(text);
        if let Some(target) = vim_find_char_on_line(text, pos, ch, forward, inclusive, count) {
            apply_target_pos(text, range, target, mode, visual)
        } else {
            range
        }
    });
    doc.set_selection(view.id, sel);
}

pub(crate) fn vim_find_next_char(cx: &mut Context) {
    vim_find_char_cmd(cx, true, true);
}

pub(crate) fn vim_find_prev_char(cx: &mut Context) {
    vim_find_char_cmd(cx, false, true);
}

pub(crate) fn vim_till_next_char(cx: &mut Context) {
    vim_find_char_cmd(cx, true, false);
}

pub(crate) fn vim_till_prev_char(cx: &mut Context) {
    vim_find_char_cmd(cx, false, false);
}

pub(crate) fn vim_repeat_find(cx: &mut Context) {
    if let Some(m) = cx.editor.vim_find_motion {
        apply_vim_find_motion(cx, m.ch, m.forward, m.inclusive, cx.count());
    }
}

pub(crate) fn vim_repeat_find_reverse(cx: &mut Context) {
    if let Some(m) = cx.editor.vim_find_motion {
        apply_vim_find_motion(cx, m.ch, !m.forward, m.inclusive, cx.count());
    }
}

pub(crate) fn vim_match_brackets(cx: &mut Context) {
    let mode = cx.editor.mode();
    let visual = cx.editor.visual_mode;
    let (view, doc) = current!(cx.editor);
    let text = doc.text().slice(..);
    let sel = doc.selection(view.id).clone().transform(|range| {
        let pos = range.cursor(text);
        if let Some(target) = vim_find_matching_bracket(doc, pos) {
            apply_target_pos(text, range, target, mode, visual)
        } else {
            range
        }
    });
    doc.set_selection(view.id, sel);
}

pub(crate) fn vim_goto_prev_paragraph(cx: &mut Context) {
    let count = cx.count();
    let mode = cx.editor.mode();
    let visual = cx.editor.visual_mode;
    let (view, doc) = current!(cx.editor);
    let text = doc.text().slice(..);
    let sel = doc.selection(view.id).clone().transform(|range| {
        let target = vim_paragraph_pos(text, range.cursor(text), false, count);
        apply_target_pos(text, range, target, mode, visual)
    });
    doc.set_selection(view.id, sel);
}

pub(crate) fn vim_goto_next_paragraph(cx: &mut Context) {
    let count = cx.count();
    let mode = cx.editor.mode();
    let visual = cx.editor.visual_mode;
    let (view, doc) = current!(cx.editor);
    let text = doc.text().slice(..);
    let sel = doc.selection(view.id).clone().transform(|range| {
        let target = vim_paragraph_pos(text, range.cursor(text), true, count);
        apply_target_pos(text, range, target, mode, visual)
    });
    doc.set_selection(view.id, sel);
}

fn vim_goto_window_align(cx: &mut Context, align: Align) {
    goto_window(cx, align);
    if cx.editor.mode() == Mode::Normal {
        let (view, doc) = current!(cx.editor);
        collapse_to_vim_cursor(doc, view.id);
    }
}

pub(crate) fn vim_goto_window_top(cx: &mut Context) {
    vim_goto_window_align(cx, Align::Top);
}

pub(crate) fn vim_goto_window_center(cx: &mut Context) {
    vim_goto_window_align(cx, Align::Center);
}

pub(crate) fn vim_goto_window_bottom(cx: &mut Context) {
    vim_goto_window_align(cx, Align::Bottom);
}

pub(crate) fn vim_search_next(cx: &mut Context) {
    search_next_or_prev_impl(
        cx,
        if cx.editor.mode() == Mode::Select {
            Movement::Extend
        } else {
            Movement::Move
        },
        Direction::Forward,
    );
    if cx.editor.mode() == Mode::Normal {
        let (view, doc) = current!(cx.editor);
        let text = doc.text().slice(..);
        let sel = doc
            .selection(view.id)
            .clone()
            .transform(|r| Range::point(clamp_normal_pos(text, r.from())));
        doc.set_selection(view.id, sel);
    }
}

pub(crate) fn vim_search_prev(cx: &mut Context) {
    search_next_or_prev_impl(
        cx,
        if cx.editor.mode() == Mode::Select {
            Movement::Extend
        } else {
            Movement::Move
        },
        Direction::Backward,
    );
    if cx.editor.mode() == Mode::Normal {
        let (view, doc) = current!(cx.editor);
        let text = doc.text().slice(..);
        let sel = doc
            .selection(view.id)
            .clone()
            .transform(|r| Range::point(clamp_normal_pos(text, r.from())));
        doc.set_selection(view.id, sel);
    }
}

fn vim_search_word_under_cursor(cx: &mut Context, dir: Direction) {
    let (view, doc) = current!(cx.editor);
    let text = doc.text().slice(..);
    let range = doc.selection(view.id).primary();
    let word_range = textobject::textobject_word(text, range, textobject::TextObject::Inside, 1, false);
    let word: String = word_range.fragment(text).into_owned();
    let word = word.trim();
    if word.is_empty() {
        return;
    }
    let query = format!(r"\b{}\b", regex::escape(word));
    let reg = cx.editor.registers.last_search_register;
    if let Err(err) = cx.editor.registers.push(reg, query) {
        cx.editor.set_error(err.to_string());
        return;
    }
    search_next_or_prev_impl(cx, Movement::Move, dir);
    if cx.editor.mode() == Mode::Normal {
        let (view, doc) = current!(cx.editor);
        let text = doc.text().slice(..);
        let sel = doc
            .selection(view.id)
            .clone()
            .transform(|r| Range::point(clamp_normal_pos(text, r.from())));
        doc.set_selection(view.id, sel);
    }
}

pub(crate) fn vim_search_word_forward(cx: &mut Context) {
    vim_search_word_under_cursor(cx, Direction::Forward);
}

pub(crate) fn vim_search_word_backward(cx: &mut Context) {
    vim_search_word_under_cursor(cx, Direction::Backward);
}

// ============================================================================
// Vim Visual Modes (v, V, C-v, Esc)
// ============================================================================

pub(crate) fn vim_normal_mode(cx: &mut Context) {
    let prev_mode = cx.editor.mode();
    cx.editor.visual_mode = VisualMode::Char;
    cx.editor.enter_normal_mode();
    let (view, doc) = current!(cx.editor);
    if prev_mode == Mode::Insert {
        // In Vim, leaving insert mode moves cursor 1 char left on the same line (if not at col 0).
        let text = doc.text().slice(..);
        let sel = doc.selection(view.id).clone().transform(|range| {
            let pos = range.cursor(text);
            let line = text.char_to_line(pos);
            let start = line_start(text, line);
            let new_pos = if pos > start {
                prev_grapheme_boundary(text, pos)
            } else {
                pos
            };
            Range::point(clamp_normal_pos(text, new_pos))
        });
        doc.set_selection(view.id, sel);
    } else {
        collapse_to_vim_cursor(doc, view.id);
    }
}

pub(crate) fn vim_visual_mode(cx: &mut Context) {
    if cx.editor.mode() == Mode::Select && cx.editor.visual_mode == VisualMode::Char {
        vim_normal_mode(cx);
        return;
    }
    cx.editor.visual_mode = VisualMode::Char;
    if cx.editor.mode() != Mode::Select {
        let (view, doc) = current!(cx.editor);
        let text = doc.text().slice(..);
        let sel = doc.selection(view.id).clone().transform(|r| {
            let pos = clamp_normal_pos(text, r.cursor(text));
            Range::new(pos, next_grapheme_boundary(text, pos))
        });
        doc.set_selection(view.id, sel);
        cx.editor.mode = Mode::Select;
    }
}

pub(crate) fn vim_visual_line_mode(cx: &mut Context) {
    if cx.editor.mode() == Mode::Select && cx.editor.visual_mode == VisualMode::Line {
        vim_normal_mode(cx);
        return;
    }
    cx.editor.visual_mode = VisualMode::Line;
    cx.editor.mode = Mode::Select;
    let (view, doc) = current!(cx.editor);
    let text = doc.text().slice(..);
    let sel = doc.selection(view.id).clone().transform(|range| {
        let (start_line, end_line) = range.line_range(text);
        if range.direction() == Direction::Backward {
            make_visual_line_range(text, end_line, start_line)
        } else {
            make_visual_line_range(text, start_line, end_line)
        }
    });
    doc.set_selection(view.id, sel);
}

pub(crate) fn vim_visual_block_mode(cx: &mut Context) {
    if cx.editor.mode() == Mode::Select && cx.editor.visual_mode == VisualMode::Block {
        vim_normal_mode(cx);
        return;
    }
    cx.editor.visual_mode = VisualMode::Block;
    cx.editor.mode = Mode::Select;
    let (view, doc) = current!(cx.editor);
    let text = doc.text().slice(..);
    let primary = doc.selection(view.id).primary();
    let pos = clamp_normal_pos(text, primary.cursor(text));
    doc.set_selection(
        view.id,
        Selection::single(pos, next_grapheme_boundary(text, pos)),
    );
}

// ============================================================================
// Vim Text Objects (used both by operators `diw`/`ci"` AND visual `viw`/`va"`)
// ============================================================================

fn compute_textobject_range(
    doc: &Document,
    loader: &helix_core::syntax::Loader,
    range: Range,
    objtype: textobject::TextObject,
    ch: char,
    count: usize,
) -> Option<Range> {
    let text = doc.text().slice(..);
    let ts = |obj_name: &str| -> Range {
        match doc.syntax() {
            Some(syntax) => {
                textobject::textobject_treesitter(text, range, objtype, obj_name, syntax, loader, count)
            }
            None => range,
        }
    };

    let result = match ch {
        'w' => textobject::textobject_word(text, range, objtype, count, false),
        'W' => textobject::textobject_word(text, range, objtype, count, true),
        'p' => textobject::textobject_paragraph(text, range, objtype, count),
        // Vim bracket aliases: b -> (), B -> {}
        'b' => textobject::textobject_pair_surround(doc.syntax(), text, range, objtype, '(', count),
        'B' => textobject::textobject_pair_surround(doc.syntax(), text, range, objtype, '{', count),
        'f' => ts("function"),
        'c' => ts("class"),
        't' => ts("class"),
        'a' => ts("parameter"),
        'g' => ts("comment"),
        'e' => ts("entry"),
        'x' => ts("xml-element"),
        'm' => textobject::textobject_pair_surround_closest(doc.syntax(), text, range, objtype, count),
        c if !c.is_ascii_alphanumeric() => {
            textobject::textobject_pair_surround(doc.syntax(), text, range, objtype, c, count)
        }
        _ => return None,
    };
    Some(result)
}

pub(crate) fn vim_visual_textobject_inner(cx: &mut Context) {
    vim_visual_textobject(cx, textobject::TextObject::Inside);
}

pub(crate) fn vim_visual_textobject_around(cx: &mut Context) {
    vim_visual_textobject(cx, textobject::TextObject::Around);
}

fn vim_visual_textobject(cx: &mut Context, objtype: textobject::TextObject) {
    let count = cx.count();
    cx.on_next_key(move |cx, event| {
        cx.editor.autoinfo = None;
        let Some(ch) = event.char() else { return };
        let (view, doc) = current!(cx.editor);
        let loader = cx.editor.syn_loader.load();
        let sel = doc.selection(view.id).clone().transform(|range| {
            compute_textobject_range(doc, &loader, range, objtype, ch, count).unwrap_or(range)
        });
        doc.set_selection(view.id, sel);
    });
}

// ============================================================================
// Vim Operator Application & Operator-Pending Engine
// ============================================================================

/// Execute a Vim operator on a pre-computed `Selection`, with optional linewise flag.
fn execute_operator_on_selection(
    cx: &mut Context,
    op: VimOperator,
    target_sel: Selection,
    linewise: bool,
    register: Option<char>,
) {
    let reg = register.unwrap_or_else(|| cx.editor.config().default_yank_register);

    let (view, doc) = current!(cx.editor);
    doc.set_selection(view.id, target_sel);

    match op {
        VimOperator::Delete => {
            vim_yank_selection_to_register(cx.editor, reg, linewise, op);
            let (view, doc) = current!(cx.editor);
            let sel = doc.selection(view.id).clone();
            let text = doc.text().slice(..);

            if linewise {
                // Only strip the preceding newline when deleting a non-newline-terminated
                // final line (e.g. "first\nsecond" with no trailing '\n').
                let tx = Transaction::delete_by_selection(doc.text(), &sel, |range| {
                    let mut from = range.from();
                    let to = range.to();
                    let ends_with_nl = to > from
                        && char_is_line_ending(text.char(prev_grapheme_boundary(text, to)));
                    if to == text.len_chars() && !ends_with_nl && from > 0 {
                        let prev = prev_grapheme_boundary(text, from);
                        if char_is_line_ending(text.char(prev)) {
                            from = prev;
                        }
                    }
                    (from, to)
                });
                doc.apply(&tx, view.id);
                let text = doc.text().slice(..);
                let sel = doc.selection(view.id).clone().transform(|r| {
                    let line = text.char_to_line(r.from().min(text.len_chars()));
                    Range::point(line_first_non_blank(text, line))
                });
                doc.set_selection(view.id, sel);
            } else {
                let tx =
                    Transaction::delete_by_selection(doc.text(), &sel, |r| (r.from(), r.to()));
                doc.apply(&tx, view.id);
                collapse_to_vim_cursor(doc, view.id);
            }
            cx.editor.mode = Mode::Normal;
            cx.editor.visual_mode = VisualMode::Char;
        }
        VimOperator::Change => {
            vim_yank_selection_to_register(cx.editor, reg, linewise, op);
            let (view, doc) = current!(cx.editor);
            if linewise {
                // Vim `cc`: keep leading indentation of the first changed line, clear the rest!
                let sel = doc.selection(view.id).clone();
                let text = doc.text().slice(..);
                let primary = sel.primary();
                let (start_line, end_line) = primary.line_range(text);
                let indent_end = {
                    let s = line_start(text, start_line);
                    let e = line_end_char_index(&text, start_line);
                    let mut p = s;
                    while p < e && text.char(p).is_whitespace() {
                        p += 1;
                    }
                    p
                };
                let del_end = line_end_char_index(&text, end_line);
                let tx = Transaction::change(doc.text(), [(indent_end, del_end, None)].into_iter())
                    .with_selection(Selection::point(indent_end));
                doc.apply(&tx, view.id);
                cx.editor.visual_mode = VisualMode::Char;
                enter_insert_mode(cx);
            } else {
                let sel = doc.selection(view.id).clone();
                let tx =
                    Transaction::delete_by_selection(doc.text(), &sel, |r| (r.from(), r.to()));
                doc.apply(&tx, view.id);
                let text = doc.text().slice(..);
                let new_sel = doc
                    .selection(view.id)
                    .clone()
                    .transform(|r| Range::point(r.from().min(text.len_chars())));
                doc.set_selection(view.id, new_sel);
                cx.editor.visual_mode = VisualMode::Char;
                enter_insert_mode(cx);
            }
        }
        VimOperator::Yank => {
            vim_yank_selection_to_register(cx.editor, reg, linewise, op);
            let (view, doc) = current!(cx.editor);
            let text = doc.text().slice(..);
            let sel = doc
                .selection(view.id)
                .clone()
                .transform(|r| Range::point(clamp_normal_pos(text, r.from())));
            doc.set_selection(view.id, sel);
            cx.editor.mode = Mode::Normal;
            cx.editor.visual_mode = VisualMode::Char;
        }
        VimOperator::Indent => {
            indent(cx);
            let (view, doc) = current!(cx.editor);
            let text = doc.text().slice(..);
            let sel = doc.selection(view.id).clone().transform(|r| {
                let line = text.char_to_line(r.from().min(text.len_chars()));
                Range::point(line_first_non_blank(text, line))
            });
            doc.set_selection(view.id, sel);
            cx.editor.mode = Mode::Normal;
            cx.editor.visual_mode = VisualMode::Char;
        }
        VimOperator::Unindent => {
            unindent(cx);
            let (view, doc) = current!(cx.editor);
            let text = doc.text().slice(..);
            let sel = doc.selection(view.id).clone().transform(|r| {
                let line = text.char_to_line(r.from().min(text.len_chars()));
                Range::point(line_first_non_blank(text, line))
            });
            doc.set_selection(view.id, sel);
            cx.editor.mode = Mode::Normal;
            cx.editor.visual_mode = VisualMode::Char;
        }
        VimOperator::Format => {
            format_selections(cx);
            let (view, doc) = current!(cx.editor);
            collapse_to_vim_cursor(doc, view.id);
            cx.editor.mode = Mode::Normal;
            cx.editor.visual_mode = VisualMode::Char;
        }
        VimOperator::Lowercase => {
            switch_to_lowercase(cx);
            let (view, doc) = current!(cx.editor);
            let text = doc.text().slice(..);
            let sel = doc
                .selection(view.id)
                .clone()
                .transform(|r| Range::point(clamp_normal_pos(text, r.from())));
            doc.set_selection(view.id, sel);
            cx.editor.mode = Mode::Normal;
            cx.editor.visual_mode = VisualMode::Char;
        }
        VimOperator::Uppercase => {
            switch_to_uppercase(cx);
            let (view, doc) = current!(cx.editor);
            let text = doc.text().slice(..);
            let sel = doc
                .selection(view.id)
                .clone()
                .transform(|r| Range::point(clamp_normal_pos(text, r.from())));
            doc.set_selection(view.id, sel);
            cx.editor.mode = Mode::Normal;
            cx.editor.visual_mode = VisualMode::Char;
        }
        VimOperator::ToggleCase => {
            switch_case(cx);
            let (view, doc) = current!(cx.editor);
            let text = doc.text().slice(..);
            let sel = doc
                .selection(view.id)
                .clone()
                .transform(|r| Range::point(clamp_normal_pos(text, r.from())));
            doc.set_selection(view.id, sel);
            cx.editor.mode = Mode::Normal;
            cx.editor.visual_mode = VisualMode::Char;
        }
        VimOperator::Comment => {
            toggle_comments(cx);
            let (view, doc) = current!(cx.editor);
            let text = doc.text().slice(..);
            let sel = doc
                .selection(view.id)
                .clone()
                .transform(|r| Range::point(clamp_normal_pos(text, r.from())));
            doc.set_selection(view.id, sel);
            cx.editor.mode = Mode::Normal;
            cx.editor.visual_mode = VisualMode::Char;
        }
    }
}

/// Yank current selection to register, guaranteeing a trailing newline for linewise yanks
/// so Vim `p`/`P` always pastes linewise even for the last line of a file.
fn vim_yank_selection_to_register(editor: &mut Editor, reg: char, linewise: bool, op: VimOperator) {
    if reg == '_' {
        return;
    }
    let (view, doc) = current_ref!(editor);
    let text = doc.text().slice(..);
    let le = doc.line_ending.as_str();
    let values: Vec<String> = doc
        .selection(view.id)
        .fragments(text)
        .map(|frag| {
            let mut s = frag.into_owned();
            if linewise && get_line_ending_of_str(&s).is_none() {
                s.push_str(le);
            }
            s
        })
        .collect();
    let count = values.len();
    let result = if op == VimOperator::Yank {
        editor.registers.write_yank(reg, values)
    } else {
        editor.registers.write(reg, values)
    };
    if let Err(err) = result {
        editor.set_error(err.to_string());
    } else if count > 0 {
        editor.set_status(format!(
            "yanked {} selection(s) to register {}",
            count, reg
        ));
    }
}

/// Launch operator-pending mode, supporting counts before & after operator, motions, and text objects.
fn start_operator_pending(cx: &mut Context, op: VimOperator) {
    let op_count = cx.count();
    let register = cx.register;

    // Show concise autoinfo hint
    let hints = [
        ("motion", "w W e E b B 0 ^ $ gg G f F t T % { } h j k l"),
        ("i / a", "Text object (w W p ( ) [ ] { } \" ' ` f c a)"),
        ("double", "Operate on current line(s)"),
        ("Esc", "Cancel"),
    ];
    cx.editor.autoinfo = Some(Info::new(op.title().to_string(), &hints));

    operator_wait_next(cx, op, op_count, None, register);
}

fn operator_wait_next(
    cx: &mut Context,
    op: VimOperator,
    op_count: usize,
    motion_count: Option<usize>,
    register: Option<char>,
) {
    cx.on_next_key(move |cx, event| {
        // Handle digits for motion count (`d2w`, `2d3w`, etc.)
        if let KeyEvent {
            code: KeyCode::Char(c @ '0'..='9'),
            modifiers: KeyModifiers::NONE,
        } = event
        {
            if c != '0' || motion_count.is_some() {
                let d = c.to_digit(10).unwrap() as usize;
                let next = motion_count.unwrap_or(0).saturating_mul(10).saturating_add(d);
                if next <= 100_000_000 {
                    operator_wait_next(cx, op, op_count, Some(next), register);
                }
                return;
            }
        }

        cx.editor.autoinfo = None;

        if matches!(event.code, KeyCode::Esc | KeyCode::Null) {
            return;
        }

        let total_count = op_count.saturating_mul(motion_count.unwrap_or(1));

        // 1. Self-doubled linewise operator: dd, cc, yy, >>, <<, ==, gcc, guu, gUU, g~~
        if op.is_self_double(event) {
            let (view, doc) = current!(cx.editor);
            let text = doc.text().slice(..);
            let last_line = last_real_line(text);
            let sel = doc.selection(view.id).clone().transform(|range| {
                let start_l = text.char_to_line(range.cursor(text));
                let end_l = (start_l + total_count.saturating_sub(1)).min(last_line);
                Range::new(line_start(text, start_l), line_end_with_newline(text, end_l))
            });
            execute_operator_on_selection(cx, op, sel, true, register);
            return;
        }

        // 2. Text objects: `i<obj>` or `a<obj>`
        if let KeyEvent {
            code: KeyCode::Char(prefix @ ('i' | 'a')),
            modifiers: KeyModifiers::NONE,
        } = event
        {
            let objtype = if prefix == 'i' {
                textobject::TextObject::Inside
            } else {
                textobject::TextObject::Around
            };
            let title = if prefix == 'i' {
                "Inner text object"
            } else {
                "Around text object"
            };
            let hints = [
                ("w / W", "Word / WORD"),
                ("p", "Paragraph"),
                ("( ) b / [ ] / { } B / < >", "Brackets"),
                ("\" / ' / `", "Quotes"),
                ("f / c / a", "Function / Class / Parameter"),
            ];
            cx.editor.autoinfo = Some(Info::new(title.to_string(), &hints));
            cx.on_next_key(move |cx, obj_ev| {
                cx.editor.autoinfo = None;
                let Some(ch) = obj_ev.char() else { return };
                let (view, doc) = current!(cx.editor);
                let loader = cx.editor.syn_loader.load();
                let mut changed = false;
                let sel = doc.selection(view.id).clone().transform(|range| {
                    if let Some(r) = compute_textobject_range(doc, &loader, range, objtype, ch, total_count) {
                        changed = true;
                        r
                    } else {
                        range
                    }
                });
                if changed {
                    let is_linewise = ch == 'p';
                    execute_operator_on_selection(cx, op, sel, is_linewise, register);
                }
            });
            return;
        }

        // 3. Find / till char motions: f, F, t, T
        if let KeyEvent {
            code: KeyCode::Char(fc @ ('f' | 'F' | 't' | 'T')),
            ..
        } = event
        {
            let forward = matches!(fc, 'f' | 't');
            let inclusive = matches!(fc, 'f' | 'F');
            cx.on_next_key(move |cx, ch_ev| {
                let Some(target_ch) = ch_ev.char() else { return };
                cx.editor.vim_find_motion = Some(VimFindMotion {
                    ch: target_ch,
                    forward,
                    inclusive,
                });
                apply_operator_find_char(cx, op, target_ch, forward, inclusive, total_count, register);
            });
            return;
        }

        // 4. `g` prefix motions: gg, ge, gE, g_
        if let KeyEvent {
            code: KeyCode::Char('g'),
            modifiers: KeyModifiers::NONE,
        } = event
        {
            cx.on_next_key(move |cx, g_ev| {
                let (view, doc) = current!(cx.editor);
                let text = doc.text().slice(..);
                match g_ev.code {
                    KeyCode::Char('g') => {
                        let target_line = motion_count
                            .map(|n| n.saturating_sub(1))
                            .unwrap_or(0)
                            .min(text.len_lines().saturating_sub(1));
                        let sel = doc.selection(view.id).clone().transform(|r| {
                            let cur_l = text.char_to_line(r.cursor(text));
                            let (lo, hi) = (cur_l.min(target_line), cur_l.max(target_line));
                            Range::new(line_start(text, lo), line_end_with_newline(text, hi))
                        });
                        execute_operator_on_selection(cx, op, sel, true, register);
                    }
                    KeyCode::Char('e') | KeyCode::Char('E') => {
                        let long_word = g_ev.code == KeyCode::Char('E');
                        let sel = doc.selection(view.id).clone().transform(|r| {
                            let pos = r.cursor(text);
                            let dest = vim_prev_word_end_pos(text, pos, total_count, long_word);
                            Range::new(dest, next_grapheme_boundary(text, pos))
                        });
                        execute_operator_on_selection(cx, op, sel, false, register);
                    }
                    KeyCode::Char('_') => {
                        let sel = doc.selection(view.id).clone().transform(|r| {
                            let pos = r.cursor(text);
                            let line = text.char_to_line(pos);
                            let mut end = line_end_char_index(&text, line);
                            while end > pos && text.char(end - 1).is_whitespace() {
                                end -= 1;
                            }
                            Range::new(pos, end.max(pos))
                        });
                        execute_operator_on_selection(cx, op, sel, false, register);
                    }
                    _ => {}
                }
            });
            return;
        }

        // 5. Standard single-key motions
        let (view, doc) = current!(cx.editor);
        let text = doc.text().slice(..);
        let last_line = last_real_line(text);

        let computed: Option<(Selection, bool)> = match event.code {
            // `w` / `W`: Vim quirk — `cw`/`cW` on a word acts like `ce`/`cE`!
            KeyCode::Char(c @ ('w' | 'W')) => {
                let long_word = c == 'W';
                let sel = doc.selection(view.id).clone().transform(|r| {
                    let pos = r.cursor(text);
                    if text.len_chars() == 0 {
                        return r;
                    }
                    if op == VimOperator::Change
                        && vim_word_class(text.char(pos.min(text.len_chars() - 1)), long_word) >= 2
                    {
                        let end = vim_next_word_end_pos(text, pos, total_count, long_word);
                        Range::new(pos, next_grapheme_boundary(text, end))
                    } else {
                        let dest = vim_next_word_start_pos(text, pos, total_count, long_word, true);
                        Range::new(pos, dest.max(pos))
                    }
                });
                Some((sel, false))
            }
            // `e` / `E` (inclusive)
            KeyCode::Char(c @ ('e' | 'E')) => {
                let long_word = c == 'E';
                let sel = doc.selection(view.id).clone().transform(|r| {
                    let pos = r.cursor(text);
                    let end = vim_next_word_end_pos(text, pos, total_count, long_word);
                    Range::new(pos, next_grapheme_boundary(text, end))
                });
                Some((sel, false))
            }
            // `b` / `B` (exclusive backward)
            KeyCode::Char(c @ ('b' | 'B')) => {
                let long_word = c == 'B';
                let sel = doc.selection(view.id).clone().transform(|r| {
                    let pos = r.cursor(text);
                    let dest = vim_prev_word_start_pos(text, pos, total_count, long_word);
                    Range::new(dest, pos)
                });
                Some((sel, false))
            }
            // `h` / Left (exclusive backward on line)
            KeyCode::Char('h') | KeyCode::Left => {
                let sel = doc.selection(view.id).clone().transform(|r| {
                    let pos = r.cursor(text);
                    let start = line_start(text, text.char_to_line(pos));
                    let dest = nth_prev_grapheme_boundary(text, pos, total_count).max(start);
                    Range::new(dest, pos)
                });
                Some((sel, false))
            }
            // `l` / Right (exclusive forward on line)
            KeyCode::Char('l') | KeyCode::Right => {
                let sel = doc.selection(view.id).clone().transform(|r| {
                    let pos = r.cursor(text);
                    let end = line_end_char_index(&text, text.char_to_line(pos));
                    let dest = nth_next_grapheme_boundary(text, pos, total_count).min(end);
                    Range::new(pos, dest)
                });
                Some((sel, false))
            }
            // `j` / Down (LINEWISE)
            KeyCode::Char('j') | KeyCode::Down => {
                let sel = doc.selection(view.id).clone().transform(|r| {
                    let cur_l = text.char_to_line(r.cursor(text));
                    let end_l = (cur_l + total_count).min(last_line);
                    Range::new(line_start(text, cur_l), line_end_with_newline(text, end_l))
                });
                Some((sel, true))
            }
            // `k` / Up (LINEWISE)
            KeyCode::Char('k') | KeyCode::Up => {
                let sel = doc.selection(view.id).clone().transform(|r| {
                    let cur_l = text.char_to_line(r.cursor(text));
                    let start_l = cur_l.saturating_sub(total_count);
                    Range::new(line_start(text, start_l), line_end_with_newline(text, cur_l))
                });
                Some((sel, true))
            }
            // `0` (exclusive to column 0)
            KeyCode::Char('0') | KeyCode::Home => {
                let sel = doc.selection(view.id).clone().transform(|r| {
                    let pos = r.cursor(text);
                    let start = line_start(text, text.char_to_line(pos));
                    Range::new(start, pos)
                });
                Some((sel, false))
            }
            // `^` (exclusive to first non-blank)
            KeyCode::Char('^') => {
                let sel = doc.selection(view.id).clone().transform(|r| {
                    let pos = r.cursor(text);
                    let dest = line_first_non_blank(text, text.char_to_line(pos));
                    Range::new(pos.min(dest), pos.max(dest))
                });
                Some((sel, false))
            }
            // `_` (LINEWISE current + count-1 lines)
            KeyCode::Char('_') => {
                let sel = doc.selection(view.id).clone().transform(|r| {
                    let cur_l = text.char_to_line(r.cursor(text));
                    let end_l = (cur_l + total_count.saturating_sub(1)).min(last_line);
                    Range::new(line_start(text, cur_l), line_end_with_newline(text, end_l))
                });
                Some((sel, true))
            }
            // `$` / End (inclusive to end of line)
            KeyCode::Char('$') | KeyCode::End => {
                let sel = doc.selection(view.id).clone().transform(|r| {
                    let pos = r.cursor(text);
                    let line = (text.char_to_line(pos) + total_count.saturating_sub(1)).min(last_line);
                    let end = line_end_char_index(&text, line);
                    Range::new(pos, end.max(pos))
                });
                Some((sel, false))
            }
            // `G` (LINEWISE to last line or motion_count line)
            KeyCode::Char('G') => {
                let target_line = motion_count
                    .map(|n| n.saturating_sub(1).min(last_line))
                    .unwrap_or(last_line);
                let sel = doc.selection(view.id).clone().transform(|r| {
                    let cur_l = text.char_to_line(r.cursor(text));
                    let (lo, hi) = (cur_l.min(target_line), cur_l.max(target_line));
                    Range::new(line_start(text, lo), line_end_with_newline(text, hi))
                });
                Some((sel, true))
            }
            // `%` (inclusive matching bracket)
            KeyCode::Char('%') => {
                let mut found = false;
                let sel = doc.selection(view.id).clone().transform(|r| {
                    let pos = r.cursor(text);
                    if let Some(m) = vim_find_matching_bracket(doc, pos) {
                        found = true;
                        let (lo, hi) = (pos.min(m), pos.max(m));
                        Range::new(lo, next_grapheme_boundary(text, hi))
                    } else {
                        r
                    }
                });
                if found {
                    Some((sel, false))
                } else {
                    None
                }
            }
            // `{` / `}` paragraph
            KeyCode::Char(c @ ('{' | '}')) => {
                let forward = c == '}';
                let sel = doc.selection(view.id).clone().transform(|r| {
                    let pos = r.cursor(text);
                    let dest = vim_paragraph_pos(text, pos, forward, total_count);
                    Range::new(pos.min(dest), pos.max(dest))
                });
                Some((sel, false))
            }
            // `;` / `,` repeat find/till
            KeyCode::Char(c @ (';' | ',')) => {
                if let Some(m) = cx.editor.vim_find_motion {
                    let fwd = if c == ';' { m.forward } else { !m.forward };
                    apply_operator_find_char(cx, op, m.ch, fwd, m.inclusive, total_count, register);
                }
                return;
            }
            _ => None,
        };

        if let Some((sel, linewise)) = computed {
            // Avoid deleting empty range on no-op backward motion at start of line
            let has_content = sel.ranges().iter().any(|r| !r.is_empty());
            if has_content || linewise || op == VimOperator::Change {
                execute_operator_on_selection(cx, op, sel, linewise, register);
            }
        }
    });
}

fn apply_operator_find_char(
    cx: &mut Context,
    op: VimOperator,
    target_ch: char,
    forward: bool,
    inclusive: bool,
    count: usize,
    register: Option<char>,
) {
    let (view, doc) = current!(cx.editor);
    let text = doc.text().slice(..);
    let mut found = false;
    let sel = doc.selection(view.id).clone().transform(|r| {
        let pos = r.cursor(text);
        if let Some(dest) = vim_find_char_on_line(text, pos, target_ch, forward, inclusive, count) {
            found = true;
            if forward {
                Range::new(pos, next_grapheme_boundary(text, dest))
            } else {
                Range::new(dest, pos)
            }
        } else {
            r
        }
    });
    if found {
        execute_operator_on_selection(cx, op, sel, false, register);
    }
}

// ============================================================================
// Public Operator Commands (Normal mode -> operator-pending, Visual mode -> apply!)
// ============================================================================

fn operator_dispatch(cx: &mut Context, op: VimOperator) {
    if cx.editor.mode() == Mode::Select {
        let linewise = cx.editor.visual_mode == VisualMode::Line;
        let register = cx.register;
        let (view, doc) = current!(cx.editor);
        let sel = doc.selection(view.id).clone();
        execute_operator_on_selection(cx, op, sel, linewise, register);
    } else {
        start_operator_pending(cx, op);
    }
}

pub(crate) fn vim_operator_delete(cx: &mut Context) {
    operator_dispatch(cx, VimOperator::Delete);
}

pub(crate) fn vim_operator_change(cx: &mut Context) {
    operator_dispatch(cx, VimOperator::Change);
}

pub(crate) fn vim_operator_yank(cx: &mut Context) {
    operator_dispatch(cx, VimOperator::Yank);
}

pub(crate) fn vim_operator_indent(cx: &mut Context) {
    operator_dispatch(cx, VimOperator::Indent);
}

pub(crate) fn vim_operator_unindent(cx: &mut Context) {
    operator_dispatch(cx, VimOperator::Unindent);
}

pub(crate) fn vim_operator_format(cx: &mut Context) {
    operator_dispatch(cx, VimOperator::Format);
}

pub(crate) fn vim_operator_lowercase(cx: &mut Context) {
    operator_dispatch(cx, VimOperator::Lowercase);
}

pub(crate) fn vim_operator_uppercase(cx: &mut Context) {
    operator_dispatch(cx, VimOperator::Uppercase);
}

pub(crate) fn vim_operator_toggle_case(cx: &mut Context) {
    operator_dispatch(cx, VimOperator::ToggleCase);
}

pub(crate) fn vim_operator_comment(cx: &mut Context) {
    operator_dispatch(cx, VimOperator::Comment);
}

// ============================================================================
// Single-key Vim Editing Commands (x, X, D, C, Y, s, S, p, P, ~, J, r, u, C-r)
// ============================================================================

pub(crate) fn vim_delete_char(cx: &mut Context) {
    if cx.editor.mode() == Mode::Select {
        vim_operator_delete(cx);
        return;
    }
    let count = cx.count();
    let register = cx.register;
    let (view, doc) = current!(cx.editor);
    let text = doc.text().slice(..);
    let sel = doc.selection(view.id).clone().transform(|r| {
        let pos = r.cursor(text);
        let end = line_end_char_index(&text, text.char_to_line(pos));
        let to = nth_next_grapheme_boundary(text, pos, count).min(end);
        Range::new(pos, to)
    });
    if sel.ranges().iter().any(|r| !r.is_empty()) {
        execute_operator_on_selection(cx, VimOperator::Delete, sel, false, register);
    }
}

pub(crate) fn vim_delete_char_before(cx: &mut Context) {
    if cx.editor.mode() == Mode::Select {
        vim_operator_delete(cx);
        return;
    }
    let count = cx.count();
    let register = cx.register;
    let (view, doc) = current!(cx.editor);
    let text = doc.text().slice(..);
    let sel = doc.selection(view.id).clone().transform(|r| {
        let pos = r.cursor(text);
        let start = line_start(text, text.char_to_line(pos));
        let from = nth_prev_grapheme_boundary(text, pos, count).max(start);
        Range::new(from, pos)
    });
    if sel.ranges().iter().any(|r| !r.is_empty()) {
        execute_operator_on_selection(cx, VimOperator::Delete, sel, false, register);
    }
}

pub(crate) fn vim_delete_to_line_end(cx: &mut Context) {
    let count = cx.count();
    let register = cx.register;
    let (view, doc) = current!(cx.editor);
    let text = doc.text().slice(..);
    let last_line = text.len_lines().saturating_sub(1);
    let sel = doc.selection(view.id).clone().transform(|r| {
        let pos = r.cursor(text);
        let line = (text.char_to_line(pos) + count.saturating_sub(1)).min(last_line);
        let end = line_end_char_index(&text, line);
        Range::new(pos, end.max(pos))
    });
    if sel.ranges().iter().any(|r| !r.is_empty()) {
        execute_operator_on_selection(cx, VimOperator::Delete, sel, false, register);
    }
}

pub(crate) fn vim_change_to_line_end(cx: &mut Context) {
    let count = cx.count();
    let register = cx.register;
    let (view, doc) = current!(cx.editor);
    let text = doc.text().slice(..);
    let last_line = text.len_lines().saturating_sub(1);
    let sel = doc.selection(view.id).clone().transform(|r| {
        let pos = r.cursor(text);
        let line = (text.char_to_line(pos) + count.saturating_sub(1)).min(last_line);
        let end = line_end_char_index(&text, line);
        Range::new(pos, end.max(pos))
    });
    execute_operator_on_selection(cx, VimOperator::Change, sel, false, register);
}

pub(crate) fn vim_yank_to_line_end(cx: &mut Context) {
    let count = cx.count();
    let register = cx.register;
    let (view, doc) = current!(cx.editor);
    let text = doc.text().slice(..);
    let last_line = text.len_lines().saturating_sub(1);
    let sel = doc.selection(view.id).clone().transform(|r| {
        let pos = r.cursor(text);
        let line = (text.char_to_line(pos) + count.saturating_sub(1)).min(last_line);
        let end = line_end_char_index(&text, line);
        Range::new(pos, end.max(pos))
    });
    execute_operator_on_selection(cx, VimOperator::Yank, sel, false, register);
}

pub(crate) fn vim_substitute_char(cx: &mut Context) {
    if cx.editor.mode() == Mode::Select {
        vim_operator_change(cx);
        return;
    }
    let count = cx.count();
    let register = cx.register;
    let (view, doc) = current!(cx.editor);
    let text = doc.text().slice(..);
    let sel = doc.selection(view.id).clone().transform(|r| {
        let pos = r.cursor(text);
        let end = line_end_char_index(&text, text.char_to_line(pos));
        let to = nth_next_grapheme_boundary(text, pos, count).min(end);
        Range::new(pos, to)
    });
    execute_operator_on_selection(cx, VimOperator::Change, sel, false, register);
}

pub(crate) fn vim_substitute_line(cx: &mut Context) {
    let count = cx.count();
    let register = cx.register;
    let (view, doc) = current!(cx.editor);
    let text = doc.text().slice(..);
    let last_line = text.len_lines().saturating_sub(1);
    let sel = doc.selection(view.id).clone().transform(|r| {
        let start_l = text.char_to_line(r.cursor(text));
        let end_l = (start_l + count.saturating_sub(1)).min(last_line);
        Range::new(line_start(text, start_l), line_end_with_newline(text, end_l))
    });
    execute_operator_on_selection(cx, VimOperator::Change, sel, true, register);
}

pub(crate) fn vim_paste_after(cx: &mut Context) {
    vim_paste_impl(cx, Paste::After);
}

pub(crate) fn vim_paste_before(cx: &mut Context) {
    vim_paste_impl(cx, Paste::Before);
}

fn vim_paste_impl(cx: &mut Context, pos: Paste) {
    let reg = cx
        .register
        .unwrap_or_else(|| cx.editor.config().default_yank_register);
    let count = cx.count();

    if cx.editor.mode() == Mode::Select {
        // In Visual mode, pasting replaces the selection with register contents (like Vim!)
        replace_selections_with_register(cx.editor, reg, count);
        vim_normal_mode(cx);
        return;
    }

    let Some(values) = cx.editor.registers.read(reg, cx.editor) else {
        return;
    };
    let values: Vec<String> = values.map(|v| v.to_string()).collect();
    if values.is_empty() {
        return;
    }
    let linewise = values.iter().any(|v| get_line_ending_of_str(v).is_some());

    let (view, doc) = current!(cx.editor);
    // Ensure a linewise paste after the last line without a trailing newline inserts a newline first
    if linewise && matches!(pos, Paste::After) {
        let text = doc.text().slice(..);
        let sel = doc.selection(view.id).clone();
        let last_line = text.len_lines().saturating_sub(1);
        let on_last_without_nl = sel.primary().cursor_line(text) == last_line
            && (text.len_chars() == 0 || !char_is_line_ending(text.char(text.len_chars() - 1)));
        if on_last_without_nl {
            let le = doc.line_ending.as_str().to_string();
            let eof = text.len_chars();
            let tx = Transaction::change(doc.text(), [(eof, eof, Some(le.into()))].into_iter());
            doc.apply(&tx, view.id);
        }
    }

    paste_impl(&values, doc, view, pos, count, Mode::Normal);

    // Collapse selection in Vim style:
    // - linewise -> first non-blank of first pasted line
    // - characterwise -> last pasted char
    let text = doc.text().slice(..);
    let sel = doc.selection(view.id).clone().transform(|r| {
        if linewise {
            let line = text.char_to_line(r.from().min(text.len_chars()));
            Range::point(line_first_non_blank(text, line))
        } else {
            let end = if r.to() > r.from() {
                prev_grapheme_boundary(text, r.to())
            } else {
                r.from()
            };
            Range::point(clamp_normal_pos(text, end))
        }
    });
    doc.set_selection(view.id, sel);
}

pub(crate) fn vim_toggle_char_case(cx: &mut Context) {
    if cx.editor.mode() == Mode::Select {
        vim_operator_toggle_case(cx);
        return;
    }
    let count = cx.count();
    let (view, doc) = current!(cx.editor);
    let text = doc.text().slice(..);
    let sel = doc.selection(view.id).clone().transform(|r| {
        let pos = r.cursor(text);
        let end = line_end_char_index(&text, text.char_to_line(pos));
        let to = nth_next_grapheme_boundary(text, pos, count).min(end);
        Range::new(pos, to)
    });
    doc.set_selection(view.id, sel);
    switch_case(cx);
    let (view, doc) = current!(cx.editor);
    let text = doc.text().slice(..);
    let sel = doc.selection(view.id).clone().transform(|r| {
        let next = clamp_normal_pos(text, r.to());
        Range::point(next)
    });
    doc.set_selection(view.id, sel);
}

pub(crate) fn vim_replace_char(cx: &mut Context) {
    let count = cx.count();
    let is_select = cx.editor.mode() == Mode::Select;
    cx.on_next_key(move |cx, event| {
        if matches!(event.code, KeyCode::Esc | KeyCode::Null) {
            return;
        }
        let mut buf = [0u8; 4];
        let (view, doc) = current!(cx.editor);
        let ch: Option<&str> = match event.code {
            KeyCode::Enter => Some(doc.line_ending.as_str()),
            KeyCode::Tab => Some("\t"),
            _ => event.unmodified_char().map(|c| &*c.encode_utf8(&mut buf[..])),
        };
        let Some(ch) = ch else { return };
        let text = doc.text().slice(..);
        let target_sel = if is_select {
            doc.selection(view.id).clone()
        } else {
            doc.selection(view.id).clone().transform(|r| {
                let pos = r.cursor(text);
                let end = line_end_char_index(&text, text.char_to_line(pos));
                let to = nth_next_grapheme_boundary(text, pos, count).min(end);
                Range::new(pos, to)
            })
        };
        let tx = Transaction::change_by_selection(doc.text(), &target_sel, |range| {
            if !range.is_empty() {
                let mut replacement = Tendril::new();
                for g in doc.text().slice(range.from()..range.to()).graphemes() {
                    let s: Cow<str> = g.into();
                    if get_line_ending_of_str(&s).is_some() {
                        replacement.push_str(&s);
                    } else {
                        replacement.push_str(ch);
                    }
                }
                (range.from(), range.to(), Some(replacement))
            } else {
                (range.from(), range.to(), None)
            }
        });
        doc.apply(&tx, view.id);
        let text = doc.text().slice(..);
        let sel = doc.selection(view.id).clone().transform(|r| {
            let p = if is_select {
                r.from()
            } else if r.to() > r.from() {
                prev_grapheme_boundary(text, r.to())
            } else {
                r.from()
            };
            Range::point(clamp_normal_pos(text, p))
        });
        doc.set_selection(view.id, sel);
        cx.editor.mode = Mode::Normal;
        cx.editor.visual_mode = VisualMode::Char;
    });
}

pub(crate) fn vim_join_lines(cx: &mut Context) {
    let count = cx.count().max(1);
    if cx.editor.mode() == Mode::Normal {
        let (view, doc) = current!(cx.editor);
        let text = doc.text().slice(..);
        let last_line = text.len_lines().saturating_sub(1);
        let sel = doc.selection(view.id).clone().transform(|r| {
            let start_l = text.char_to_line(r.cursor(text));
            let end_l = (start_l + count).min(last_line);
            Range::new(line_start(text, start_l), line_end_char_index(&text, end_l))
        });
        doc.set_selection(view.id, sel);
    }
    join_selections_space(cx);
    let (view, doc) = current!(cx.editor);
    collapse_to_vim_cursor(doc, view.id);
    cx.editor.mode = Mode::Normal;
    cx.editor.visual_mode = VisualMode::Char;
}

pub(crate) fn vim_undo(cx: &mut Context) {
    undo(cx);
    let (view, doc) = current!(cx.editor);
    collapse_to_vim_cursor(doc, view.id);
}

pub(crate) fn vim_redo(cx: &mut Context) {
    redo(cx);
    let (view, doc) = current!(cx.editor);
    collapse_to_vim_cursor(doc, view.id);
}

pub(crate) fn vim_append_mode(cx: &mut Context) {
    let (view, doc) = current!(cx.editor);
    let text = doc.text().slice(..);
    let sel = doc.selection(view.id).clone().transform(|r| {
        let pos = r.cursor(text);
        let line = text.char_to_line(pos);
        let end = line_end_char_index(&text, line);
        let target = if pos < end {
            next_grapheme_boundary(text, pos)
        } else {
            end
        };
        Range::point(target)
    });
    doc.set_selection(view.id, sel);
    cx.editor.visual_mode = VisualMode::Char;
    enter_insert_mode(cx);
}

pub(crate) fn vim_insert_at_line_start(cx: &mut Context) {
    let is_block = cx.editor.mode() == Mode::Select && cx.editor.visual_mode == VisualMode::Block;
    let (view, doc) = current!(cx.editor);
    let text = doc.text().slice(..);
    let sel = doc.selection(view.id).clone().transform(|r| {
        if is_block {
            Range::point(r.from())
        } else {
            let line = text.char_to_line(r.cursor(text));
            Range::point(line_first_non_blank(text, line))
        }
    });
    doc.set_selection(view.id, sel);
    cx.editor.visual_mode = VisualMode::Char;
    enter_insert_mode(cx);
}

pub(crate) fn vim_insert_at_line_end(cx: &mut Context) {
    let is_block = cx.editor.mode() == Mode::Select && cx.editor.visual_mode == VisualMode::Block;
    let (view, doc) = current!(cx.editor);
    let text = doc.text().slice(..);
    let sel = doc.selection(view.id).clone().transform(|r| {
        if is_block {
            Range::point(r.to())
        } else {
            let line = text.char_to_line(r.cursor(text));
            Range::point(line_end_char_index(&text, line))
        }
    });
    doc.set_selection(view.id, sel);
    cx.editor.visual_mode = VisualMode::Char;
    enter_insert_mode(cx);
}

pub(crate) fn vim_flip_selection(cx: &mut Context) {
    let (view, doc) = current!(cx.editor);
    let sel = doc.selection(view.id).clone().transform(|r| r.flip());
    doc.set_selection(view.id, sel);
}

pub(crate) fn vim_record_macro(cx: &mut Context) {
    if cx.editor.macro_recording.is_some() {
        record_macro(cx);
    } else {
        cx.on_next_key(|cx, event| {
            let Some(reg) = event.char() else { return };
            if !reg.is_ascii_alphanumeric() && reg != '@' {
                return;
            }
            cx.register = Some(reg);
            record_macro(cx);
        });
    }
}

pub(crate) fn vim_replay_macro(cx: &mut Context) {
    let count = cx.count;
    cx.on_next_key(move |cx, event| {
        let Some(reg) = event.char() else { return };
        cx.count = count;
        cx.register = Some(reg);
        replay_macro(cx);
    });
}

pub(crate) fn vim_save_and_quit(cx: &mut Context) {
    let mut comp_cx = compositor::Context {
        editor: cx.editor,
        scroll: None,
        jobs: cx.jobs,
    };
    if let Err(err) = typed::execute_command(
        &mut comp_cx,
        typed::TYPABLE_COMMAND_MAP["write-quit"],
        "",
        PromptEvent::Validate,
    ) {
        cx.editor.set_error(err.to_string());
    }
}

pub(crate) fn vim_force_quit(cx: &mut Context) {
    let mut comp_cx = compositor::Context {
        editor: cx.editor,
        scroll: None,
        jobs: cx.jobs,
    };
    if let Err(err) = typed::execute_command(
        &mut comp_cx,
        typed::TYPABLE_COMMAND_MAP["quit!"],
        "",
        PromptEvent::Validate,
    ) {
        cx.editor.set_error(err.to_string());
    }
}

// ============================================================================
// Window navigation that seamlessly crosses into/out of the Explorer sidebar!
// ============================================================================

pub(crate) fn vim_jump_view_left(cx: &mut Context) {
    let focus = cx.editor.tree.focus;
    if cx
        .editor
        .tree
        .find_split_in_direction(focus, tree::Direction::Left)
        .is_some()
    {
        cx.editor.focus_direction(tree::Direction::Left);
    } else if cx.editor.config().explorer.position == ExplorerPosition::Left {
        cx.callback.push(Box::new(|compositor, _| {
            if let Some(editor_view) = compositor.find::<ui::EditorView>() {
                editor_view.focus_explorer_if_open();
            }
        }));
    }
}

pub(crate) fn vim_jump_view_right(cx: &mut Context) {
    let focus = cx.editor.tree.focus;
    if cx
        .editor
        .tree
        .find_split_in_direction(focus, tree::Direction::Right)
        .is_some()
    {
        cx.editor.focus_direction(tree::Direction::Right);
    } else if cx.editor.config().explorer.position == ExplorerPosition::Right {
        cx.callback.push(Box::new(|compositor, _| {
            if let Some(editor_view) = compositor.find::<ui::EditorView>() {
                editor_view.focus_explorer_if_open();
            }
        }));
    }
}

// ============================================================================
// Snacks-style Explorer Sidebar commands (bound to <space>e, <space>E, etc.)
// ============================================================================

pub(crate) fn snacks_explorer_toggle(cx: &mut Context) {
    cx.callback.push(Box::new(|compositor, cx| {
        if let Some(editor_view) = compositor.find::<ui::EditorView>() {
            editor_view.toggle_explorer(cx.editor, None);
        }
    }));
}

pub(crate) fn snacks_explorer_open_cwd(cx: &mut Context) {
    cx.callback.push(Box::new(|compositor, cx| {
        let dir = doc!(cx.editor)
            .path()
            .and_then(|p| p.parent())
            .map(Path::to_path_buf)
            .unwrap_or_else(helix_stdx::env::current_working_dir);
        if let Some(editor_view) = compositor.find::<ui::EditorView>() {
            editor_view.toggle_explorer(cx.editor, Some(dir));
        }
    }));
}

pub(crate) fn snacks_explorer_reveal(cx: &mut Context) {
    cx.callback.push(Box::new(|compositor, cx| {
        let current_file = doc!(cx.editor).path().map(Path::to_path_buf);
        if let Some(editor_view) = compositor.find::<ui::EditorView>() {
            editor_view.reveal_in_explorer(cx.editor, current_file.as_deref());
        }
    }));
}

// Suppress unused import warnings when Rect isn't directly referenced
const _: Option<Rect> = None;
