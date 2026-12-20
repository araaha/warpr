//! Hint labels spread over the screen, `alphabet.len()²` of them.

/// One label and the point it stands for, in surface-local logical pixels.
#[derive(Clone, Debug, PartialEq)]
pub struct Hint {
    pub label: Vec<char>,
    pub x: f64,
    pub y: f64,
}

/// A grid of `n × n` hints over a `width × height` area: the first character picks the row and
/// the second the column, so hints that share a first key sit together.
pub fn layout(alphabet: &[char], width: f64, height: f64) -> Vec<Hint> {
    let n = alphabet.len();
    let (cell_w, cell_h) = (width / n as f64, height / n as f64);
    let mut out = Vec::with_capacity(n * n);
    for (row, &r) in alphabet.iter().enumerate() {
        for (col, &c) in alphabet.iter().enumerate() {
            out.push(Hint {
                label: vec![r, c],
                x: (col as f64 + 0.5) * cell_w,
                y: (row as f64 + 0.5) * cell_h,
            });
        }
    }
    out
}

/// The hints still matching `typed`.
pub fn matching<'a>(hints: &'a [Hint], typed: &'a [char]) -> impl Iterator<Item = &'a Hint> + 'a {
    hints.iter().filter(move |h| h.label.starts_with(typed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_of_two_char_labels() {
        let alpha: Vec<char> = "abc".chars().collect();
        let hints = layout(&alpha, 300.0, 600.0);
        assert_eq!(hints.len(), 9);
        assert_eq!(hints[0].label, vec!['a', 'a']);
        assert_eq!((hints[0].x, hints[0].y), (50.0, 100.0));
        assert_eq!(hints[5].label, vec!['b', 'c']);
        assert_eq!((hints[5].x, hints[5].y), (250.0, 300.0));
        assert_eq!(matching(&hints, &['c']).count(), 3);
        assert_eq!(matching(&hints, &['c', 'a']).count(), 1);
    }
}
