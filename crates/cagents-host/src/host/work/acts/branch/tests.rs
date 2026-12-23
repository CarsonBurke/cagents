use super::*;

#[test]
fn the_text_is_what_the_commits_say() {
    let said = |messages: &[&str]| {
        let Text { title, body } = text("fix/login", messages);
        (title, body)
    };
    let pair = |title: &str, body: &str| (title.to_owned(), body.to_owned());
    assert_eq!(said(&[]), pair("fix/login", ""));
    assert_eq!(said(&["Fix it\n"]), pair("Fix it", ""));
    assert_eq!(said(&["Fix it\n\nWhy.\n"]), pair("Fix it", "Why."));
    assert_eq!(
        said(&["Fix it\n\nWhy.\n", "Test it\n"]),
        pair("Fix it", "- Fix it\n- Test it")
    );
    assert_eq!(said(&["Fix\tit"]), pair("Fix it", ""));
    let (title, body) = said(&[&format!("{}\n\n{}", "é".repeat(300), "é".repeat(60_000))]);
    assert_eq!(title.chars().count(), MAX_TITLE_CHARS + 1);
    assert_eq!(body.len(), MAX_BODY_BYTES);
}

#[test]
fn only_a_push_that_would_drop_commits_is_behind() {
    let says = |flag: &str, why: &str| {
        let line = format!("To hub\n{flag}\tabc:refs/heads/fix\t{why}\nDone\n");
        is_behind(line.as_bytes())
    };
    assert!(says("!", "[rejected] (fetch first)"));
    assert!(says("!", "[rejected] (non-fast-forward)"));
    assert!(!says(
        "!",
        "[remote rejected] (protected branch hook declined)"
    ));
    assert!(!says("*", "[new branch]"));
}
