use unicode_segmentation::UnicodeSegmentation;

/// The value of a [`TextInput`].
///
/// [`TextInput`]: super::TextInput
// TODO: Reduce allocations, cache results (?)
#[derive(Debug, Clone)]
pub struct Value {
    graphemes: Vec<String>,
}

impl Value {
    /// Creates a new [`Value`] from a string slice.
    pub fn new(string: &str) -> Self {
        let graphemes = UnicodeSegmentation::graphemes(string, true)
            .map(String::from)
            .collect();

        Self { graphemes }
    }

    /// Returns whether the [`Value`] is empty or not.
    ///
    /// A [`Value`] is empty when it contains no graphemes.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the total amount of graphemes in the [`Value`].
    pub fn len(&self) -> usize {
        self.graphemes.len()
    }

    /// Returns the position of the previous start of a word from the given
    /// grapheme `index`.
    pub fn previous_start_of_word(&self, index: usize) -> usize {
        let text = self.to_string();
        let byte = self.byte_index_at_grapheme(index);
        self.grapheme_index_at_byte(previous_word_boundary(&text, byte))
    }

    /// Returns the position of the next end of a word from the given grapheme
    /// `index`.
    pub fn next_end_of_word(&self, index: usize) -> usize {
        let text = self.to_string();
        let byte = self.byte_index_at_grapheme(index);
        self.grapheme_index_at_byte(next_word_boundary(&text, byte))
    }

    /// Returns a new [`Value`] containing the graphemes from `start` until the
    /// given `end`.
    pub fn select(&self, start: usize, end: usize) -> Self {
        let graphemes =
            self.graphemes[start.min(self.len())..end.min(self.len())].to_vec();

        Self { graphemes }
    }

    /// Returns a new [`Value`] containing the graphemes until the given
    /// `index`.
    pub fn until(&self, index: usize) -> Self {
        let graphemes = self.graphemes[..index.min(self.len())].to_vec();

        Self { graphemes }
    }

    /// Inserts a new `char` at the given grapheme `index`.
    pub fn insert(&mut self, index: usize, c: char) {
        self.graphemes.insert(index, c.to_string());

        self.graphemes =
            UnicodeSegmentation::graphemes(&self.to_string() as &str, true)
                .map(String::from)
                .collect();
    }

    /// Inserts a bunch of graphemes at the given grapheme `index`.
    pub fn insert_many(&mut self, index: usize, mut value: Value) {
        let _ = self
            .graphemes
            .splice(index..index, value.graphemes.drain(..));
    }

    /// Removes the grapheme at the given `index`.
    pub fn remove(&mut self, index: usize) {
        let _ = self.graphemes.remove(index);
    }

    /// Removes the graphemes from `start` to `end`.
    pub fn remove_many(&mut self, start: usize, end: usize) {
        let _ = self.graphemes.splice(start..end, std::iter::empty());
    }

    /// Returns a new [`Value`] with all its graphemes replaced with the
    /// dot ('•') character.
    pub fn secure(&self) -> Self {
        Self {
            graphemes: std::iter::repeat_n(
                String::from("•"),
                self.graphemes.len(),
            )
            .collect(),
        }
    }

    /// Converts a grapheme index to a byte index in the underlying string.
    pub fn byte_index_at_grapheme(&self, grapheme_index: usize) -> usize {
        self.graphemes[..grapheme_index.min(self.graphemes.len())]
            .iter()
            .map(|g| g.len())
            .sum()
    }

    /// Converts a byte index to a grapheme index.
    pub fn grapheme_index_at_byte(&self, byte_index: usize) -> usize {
        let mut bytes = 0;
        for (i, g) in self.graphemes.iter().enumerate() {
            if bytes >= byte_index {
                return i;
            }
            bytes += g.len();
        }
        self.graphemes.len()
    }
}

impl std::fmt::Display for Value {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.graphemes.concat())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WordRunKind {
    Space,
    Word,
    Punct,
}

fn classify_word_segment(segment: &str) -> WordRunKind {
    if segment.chars().all(char::is_whitespace) {
        WordRunKind::Space
    } else if segment.chars().any(char::is_alphanumeric) {
        WordRunKind::Word
    } else {
        WordRunKind::Punct
    }
}

fn floor_char_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn line_slice_around(text: &str, index: usize) -> (usize, usize) {
    let bytes = text.as_bytes();
    let mut start = index;
    while start > 0 && !matches!(bytes[start - 1], b'\n' | b'\r') {
        start -= 1;
    }
    let mut end = index;
    while end < bytes.len() && !matches!(bytes[end], b'\n' | b'\r') {
        end += 1;
    }
    (start, end)
}

fn word_runs(line: &str) -> Vec<(usize, usize, WordRunKind)> {
    let mut runs: Vec<(usize, usize, WordRunKind)> = Vec::new();
    for (start, segment) in line.split_word_bound_indices() {
        let end = start + segment.len();
        let kind = classify_word_segment(segment);
        if matches!(kind, WordRunKind::Space | WordRunKind::Punct)
            && let Some((_, last_end, last_kind)) = runs.last_mut()
            && *last_kind == kind
        {
            *last_end = end;
            continue;
        }
        runs.push((start, end, kind));
    }
    runs
}

fn previous_word_boundary(text: &str, index: usize) -> usize {
    let index = floor_char_boundary(text, index);
    if index == 0 {
        return 0;
    }
    let bytes = text.as_bytes();
    if bytes[index - 1] == b'\n' {
        return if index >= 2 && bytes[index - 2] == b'\r' {
            index - 2
        } else {
            index - 1
        };
    }
    if bytes[index - 1] == b'\r' {
        return index - 1;
    }
    let (line_start, line_end) = line_slice_around(text, index);
    let rel = index - line_start;
    let runs = word_runs(&text[line_start..line_end]);
    let mut iter = runs.into_iter().filter(|(start, _, _)| *start < rel).rev();
    let Some((start, _, kind)) = iter.next() else {
        return line_start;
    };
    if kind != WordRunKind::Space {
        return line_start + start;
    }
    match iter.next() {
        Some((prev_start, _, _)) => line_start + prev_start,
        None => line_start,
    }
}

fn next_word_boundary(text: &str, index: usize) -> usize {
    let index = floor_char_boundary(text, index);
    if index >= text.len() {
        return text.len();
    }
    let bytes = text.as_bytes();
    if bytes[index] == b'\r' {
        return if index + 1 < bytes.len() && bytes[index + 1] == b'\n' {
            index + 2
        } else {
            index + 1
        };
    }
    if bytes[index] == b'\n' {
        return index + 1;
    }
    let (line_start, line_end) = line_slice_around(text, index);
    let rel = index - line_start;
    let runs = word_runs(&text[line_start..line_end]);
    let mut iter = runs.into_iter().filter(|(_, end, _)| *end > rel);
    let Some((_, end, kind)) = iter.next() else {
        return line_end;
    };
    if kind != WordRunKind::Space {
        return line_start + end;
    }
    match iter.next() {
        Some((_, next_end, _)) => line_start + next_end,
        None => line_end,
    }
}
