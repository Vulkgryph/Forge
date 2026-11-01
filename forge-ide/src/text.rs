// SPDX-License-Identifier: Apache-2.0
//! Text handling that has to survive whatever a person or a model produces.

/// Truncate to at most `max` **characters**, cutting on a character boundary.
///
/// `&s[..n]` slices by byte, and panics when byte `n` lands inside a multi-byte
/// character. That is not an edge case for this program: everything truncated
/// here is text someone typed or a model wrote — an emoji in a prompt, a CJK
/// identifier, an accented word, or the box-drawing characters models reach for
/// when they draw a diagram. One of those straddling the cut is enough to take
/// the process down, which is how a `▎` in a first message crashed a session.
pub fn truncate_chars(s: &str, max: usize) -> &str {
    match s.char_indices().nth(max) {
        Some((byte_index, _)) => &s[..byte_index],
        None => s,
    }
}

#[cfg(test)]
mod tests {
    use super::truncate_chars;

    /// Plain ASCII behaves exactly as a byte slice would.
    #[test]
    fn ascii_cuts_where_asked() {
        assert_eq!(truncate_chars("hello world", 5), "hello");
        assert_eq!(truncate_chars("hello", 5), "hello");
        assert_eq!(truncate_chars("hi", 5), "hi");
        assert_eq!(truncate_chars("", 5), "");
    }

    /// The case that crashed: a multi-byte character straddling the cut.
    /// `▎` is three bytes, so a byte slice at 1 or 2 lands inside it.
    #[test]
    fn a_multibyte_character_across_the_cut_does_not_panic() {
        let s = "a\u{258E}b";                 // a ▎ b
        assert_eq!(truncate_chars(s, 1), "a");
        assert_eq!(truncate_chars(s, 2), "a\u{258E}");
        assert_eq!(truncate_chars(s, 3), s);
        assert_eq!(truncate_chars(s, 99), s);
    }

    /// Counted in characters, not bytes, so a limit means what a reader expects.
    #[test]
    fn the_limit_counts_characters() {
        let cjk = "\u{4F60}\u{597D}\u{4E16}\u{754C}"; // four 3-byte characters
        assert_eq!(truncate_chars(cjk, 2).chars().count(), 2);
        assert_eq!(truncate_chars(cjk, 4), cjk);

        // An emoji outside the BMP is four bytes and still one cut point.
        let emoji = "\u{1F600}\u{1F600}";
        assert_eq!(truncate_chars(emoji, 1), "\u{1F600}");
    }

    /// Every cut point of a mixed string is a valid boundary — the property
    /// that matters, since callers pick the limit, not this function.
    #[test]
    fn every_cut_point_is_a_boundary() {
        let s = "ab\u{258E}\u{1F600}c\u{00E9}d\u{4F60}";
        for n in 0..=s.chars().count() + 3 {
            let cut = truncate_chars(s, n);
            assert!(s.starts_with(cut), "cut at {n} is not a prefix");
        }
    }
}

/// How wide a label may be when something else is anchored to the right edge.
///
/// `text_left` is where the label starts, `right_edge` is the row or tab's
/// right side, and `reserved` is what has to stay clear — a git status badge,
/// a tab's close button. The floor matters: subtracting a constant from a
/// width that shrinks produces a negative number, and a negative width paints
/// nothing at all rather than clipping.
///
/// One function rather than the expression written out at each site. Every
/// case of this so far has been a label painted at an absolute position with
/// no width, running over the thing beside it:
///
///   * a file's name covering its own modified/new indicator, so a modified
///     file looked unmodified — but only when the name was long, which reads
///     as the name rendering oddly rather than as a missing badge;
///   * an agent tab's chat description running over the × that closes it;
///   * a terminal tab's title doing the same.
///
/// The tests for the first one had their own copy of this arithmetic, so
/// removing the floor from the real code left them all passing. They call
/// this now.
pub fn label_width(text_left: f32, right_edge: f32, reserved: f32) -> f32 {
    (right_edge - reserved - text_left).max(16.0)
}

/// A single-line galley that stops with an ellipsis rather than overrunning.
///
/// `painter().text()` neither wraps nor clips — it draws the whole string
/// wherever it is told to, which is why a label positioned by hand overruns
/// whatever sits to its right instead of being cut off.
pub fn elided_galley(
    ui: &egui::Ui,
    text: impl Into<String>,
    font: egui::FontId,
    color: egui::Color32,
    max_width: f32,
) -> std::sync::Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::simple_singleline(text.into(), font, color);
    job.wrap.max_width = max_width;
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    job.wrap.overflow_character = Some('…');
    ui.fonts(|f| f.layout_job(job))
}

#[cfg(test)]
mod label_width_tests {
    use super::label_width;

    /// A long name must stop before the status badge rather than be painted
    /// over it.
    #[test]
    fn a_label_never_reaches_what_is_reserved() {
        let right = 260.0;
        let left = 28.0;
        let reserved = 14.0 + 9.0 + 6.0; // edge inset, letter, gap
        let w = label_width(left, right, reserved);
        assert!(
            left + w <= right - 14.0,
            "the label may extend to {}, and the badge starts at {}",
            left + w,
            right - 14.0
        );
    }

    #[test]
    fn nothing_reserved_means_a_wider_label() {
        let with = label_width(28.0, 260.0, 14.0 + 9.0 + 6.0);
        let without = label_width(28.0, 260.0, 4.0);
        assert!(without > with, "an unmarked row was narrowed for a badge it does not have");
    }

    /// The floor, which is the half that was untested: a row narrower than its
    /// own reservations must still ask for a positive width.
    #[test]
    fn a_very_narrow_row_still_asks_for_something() {
        assert!(label_width(28.0, 40.0, 29.0) >= 16.0);
        assert!(label_width(28.0, 10.0, 29.0) >= 16.0, "a negative width would paint nothing");
    }

    /// A tab is the narrowest case: 60 points wide, 8 of left padding and 22
    /// kept clear for the ×. The title must still get room, and must not
    /// reach the button.
    #[test]
    fn a_minimum_width_tab_leaves_the_close_button_alone() {
        let tab_left = 0.0;
        let tab_right = 60.0;
        let text_left = tab_left + 8.0;
        let reserved = 22.0;
        let w = label_width(text_left, tab_right, reserved);
        assert!(w > 0.0);
        assert!(
            text_left + w <= tab_right - 18.0,
            "the title may extend to {}, and the × starts at {}",
            text_left + w,
            tab_right - 18.0
        );
    }
}
