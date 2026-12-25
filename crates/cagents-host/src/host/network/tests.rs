use super::*;

fn seen() -> Seen {
    Seen {
        running: "0.2.20".into(),
        wanted: None,
        coming: None,
        on_trial: false,
        offer: None,
        preparing: None,
        back: None,
        trouble: None,
    }
}

fn some(word: &str) -> Option<String> {
    Some(word.to_owned())
}

fn preparing(state: &str, version: Option<&str>, why: Option<&str>) -> Option<Preparing> {
    Some(Preparing {
        state: state.into(),
        version: version.map(Into::into),
        why: why.map(Into::into),
        ..Preparing::default()
    })
}

#[test]
fn the_button_goes_from_the_offer_to_the_version_that_runs() {
    let mut status = Status::default();
    let mut show = |seen: Seen, news: News| {
        seen.show(news, &mut status);
        status.clone()
    };
    let fetching = Seen {
        preparing: preparing("fetching", Some("0.2.21"), None),
        ..seen()
    };
    let shown = show(fetching, News::default());
    assert_eq!(shown.here.preparing, some("0.2.21"));
    assert_eq!(shown.button(), None);

    let offers = || Seen {
        offer: some("0.2.21"),
        back: some("0.2.19"),
        ..seen()
    };
    let shown = show(offers(), News::default());
    assert_eq!(shown.button().unwrap().label(), "Update to 0.2.21");
    assert!(shown.offer.unwrap().notes.unwrap().ends_with("0.2.21"));
    assert_eq!(shown.here.back, some("0.2.19"));

    // From the press on, before and while the other version starts.
    let pressed = Seen {
        wanted: some("0.2.21"),
        ..offers()
    };
    let coming = Seen {
        coming: some("0.2.21"),
        ..offers()
    };
    for seen in [pressed, coming] {
        let shown = show(seen, News::default());
        assert_eq!(shown.button().unwrap().label(), "Updating to 0.2.21");
        assert_eq!(shown.offer, None);
    }

    // The new one says so as well until everything goes on in it.
    let new = |on_trial| Seen {
        running: "0.2.21".into(),
        wanted: some("0.2.21"),
        back: some("0.2.20"),
        on_trial,
        ..seen()
    };
    let shown = show(new(true), News::default());
    assert_eq!(shown.button().unwrap().label(), "Updating to 0.2.21");
    let news = News {
        updated: some("0.2.20"),
        went_back: None,
    };
    let shown = show(new(false), news);
    assert_eq!(shown.button(), None);
    assert_eq!(shown.updated(), "Updated to 0.2.21");
    // It is said until somebody has heard it.
    let shown = show(new(false), News::default());
    assert_eq!(shown.here.updated, some("0.2.20"));
}

#[test]
fn a_version_that_did_not_work_is_told_until_there_is_another() {
    let mut status = Status::default();
    let news = News {
        updated: None,
        went_back: Some(WentBack {
            version: "0.2.21".into(),
            reason: sentence("it ended (signal: 11)"),
        }),
    };
    seen().show(news, &mut status);
    seen().show(News::default(), &mut status);
    let told = status.went_back().unwrap();
    assert!(told.ends_with("It ended (signal: 11)"), "{told}");
    let offers = |offer| Seen {
        offer: some(offer),
        ..seen()
    };
    let stays = |seen: Seen| {
        let mut status = status.clone();
        seen.show(News::default(), &mut status);
        status.here.went_back.is_some()
    };
    assert!(stays(offers("0.2.21")));
    assert!(!stays(offers("0.2.22")));
    // Somebody tries the same one again.
    let again = Seen {
        coming: some("0.2.21"),
        ..seen()
    };
    assert!(!stays(again));
}

#[test]
fn what_keeps_a_version_away_is_told_to_those_who_wait_for_it() {
    let shown = |wanted: Option<&str>, state: &str| {
        let mut status = Status::default();
        let seen = Seen {
            wanted: wanted.map(Into::into),
            preparing: preparing(
                state,
                Some("0.2.21"),
                (state == Preparing::FAILED).then_some("It needs more space"),
            ),
            ..seen()
        };
        seen.show(News::default(), &mut status);
        assert_eq!(status.here.preparing, None);
        (
            status.here.trouble.is_some(),
            status.here.updating.is_some(),
        )
    };
    assert_eq!(shown(None, Preparing::OFFLINE), (false, false));
    assert_eq!(shown(Some("0.2.21"), Preparing::OFFLINE), (true, false));
    assert_eq!(shown(None, Preparing::FAILED), (true, false));
    // It runs already.
    assert_eq!(shown(Some("0.2.20"), Preparing::OFFLINE), (false, false));
}
