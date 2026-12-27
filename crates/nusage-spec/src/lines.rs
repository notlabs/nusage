//! Lines of a text, for diagnostics.

/// Gives the line, from 1, of an offset in `text`.
/// It indexes the text once, because a large spec asks for the line of each of its nodes.
pub(crate) fn line_of(text: &str) -> impl Fn(usize) -> usize + use<> {
    let breaks: Vec<usize> = text.match_indices('\n').map(|(at, _)| at).collect();
    move |offset| breaks.partition_point(|at| *at < offset) + 1
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_line_break_belongs_to_the_line_it_ends() {
        let line_of = super::line_of("a\n\nbc");
        assert_eq!([0, 1, 2, 3, 4, 5, 9].map(line_of), [1, 1, 2, 3, 3, 3, 3]);
        assert_eq!(super::line_of("")(0), 1);
    }
}
