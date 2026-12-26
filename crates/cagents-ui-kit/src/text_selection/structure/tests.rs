//! What a whole document, and some of the blocks in it, are copied as.
use super::*;

fn copied(source: &str) -> String {
    let items = crate::code_fence::parse(source);
    let fences = crate::code_fence::Fences::default();
    let settings = crate::design::markdown_settings(&Theme::dark(), 16.0);
    copied_whole(crate::code_fence::view(&items, settings, &fences))
}

#[test]
fn paragraphs_headings_and_quotes_have_a_blank_line_between_them() {
    assert_eq!(
        copied("# Title\n\nFirst.\n\n> Quoted.\n\nLast."),
        "Title\n\nFirst.\n\nQuoted.\n\nLast."
    );
}

#[test]
fn lists_keep_their_markers_numbers_boxes_and_nesting() {
    assert_eq!(
        copied(
            "Do this:\n\n9. Build\n10. Ship\n    - to staging\n    - to everyone\n\n\
             After:\n\n- [x] Read\n- [ ] Write"
        ),
        "Do this:\n\n9. Build\n10. Ship\n    - to staging\n    - to everyone\n\n\
         After:\n\n- [x] Read\n- [ ] Write"
    );
}

#[test]
fn an_items_later_blocks_stay_under_it() {
    assert_eq!(
        copied("- Run it:\n\n  ```sh\n  one\n\n  two\n  ```\n\n  Then look.\n- Stop"),
        "- Run it:\n\n  one\n\n  two\n\n  Then look.\n- Stop"
    );
}

#[test]
fn code_alone_is_copied_as_it_stands() {
    assert_eq!(
        copied("```py\ndef f():\n    return 1\n```"),
        "def f():\n    return 1"
    );
}

#[test]
fn a_table_is_copied_by_its_rows_and_columns() {
    // The corner says nothing, and still holds its column's place.
    assert_eq!(
        copied(
            "Costs:\n\n| | Old | New |\n|---|---|---|\n| Disk | 1 | |\n| \"Net\" | 2 | 3 |\n\nDone."
        ),
        "Costs:\n\n\tOld\tNew\nDisk\t1\t\n\"\"\"Net\"\"\"\t2\t3\n\nDone."
    );
}

/// Copies `range` of two rows of two cells after a paragraph.
fn copied_from_table(range: (Endpoint, Endpoint)) -> String {
    let mut copied = Copied::new(range);
    let block = |copied: &mut Copied, plain: &str| {
        copied.block(&Selectable {
            plain: plain.into(),
            markdown: true,
            ..Selectable::default()
        });
    };
    let cross = |copied: &mut Copied, place: Place, begins: bool| {
        copied.cross(&Boundary { place, begins });
    };
    block(&mut copied, "Before");
    cross(&mut copied, Place::Table, true);
    for row in [["one", "two"], ["three", "four"]] {
        for (column, text) in row.into_iter().enumerate() {
            cross(&mut copied, Place::Cell(column), true);
            block(&mut copied, text);
            cross(&mut copied, Place::Cell(column), false);
        }
    }
    cross(&mut copied, Place::Table, false);
    copied.text()
}

#[test]
fn part_of_a_table_is_copied_from_cell_to_cell() {
    let at = |block, byte| Endpoint { block, byte };
    assert_eq!(copied_from_table((at(2, 1), at(4, 2))), "wo\nthree\tfo");
    assert_eq!(copied_from_table((at(3, 1), at(3, 4))), "hre");
    // From the end of a cell and to the start of another takes neither.
    assert_eq!(copied_from_table((at(1, 3), at(3, 0))), "two");
    assert_eq!(copied_from_table((at(0, 3), at(1, 3))), "ore\n\none");
}

/// Text that isn't Markdown is copied as it always was: a line for each,
/// the empty ones too.
#[test]
fn other_texts_take_a_line_each() {
    let mut copied = Copied::new((Endpoint { block: 0, byte: 2 }, Endpoint::END));
    for plain in ["one", "", "- three"] {
        copied.block(&Selectable {
            plain: plain.into(),
            ..Selectable::default()
        });
    }
    assert_eq!(copied.text(), "e\n\n- three");
}
