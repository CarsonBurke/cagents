use super::*;
use cagents::process::ProcessFailureKind;

fn device(transport: Transport) -> DeviceReview {
    DeviceReview::with_transport("/srv/demo".into(), Some("studio".into()), transport)
}

fn key() -> PullRequestKey {
    PullRequestKey::new(
        GitHubRepoKey::new("github.com", None, "octo-org", "demo").unwrap(),
        7,
    )
    .unwrap()
}

/// A device too old to answer a review says to update it, as a request
/// that never ran, and a lost answer is not mistaken for one.
#[test]
fn an_older_device_says_to_update_it_to_review() {
    let older = device(Arc::new(|_| {
        Err(format!(
            "{}: unknown variant `Review`",
            super::super::UNREADABLE_REQUEST
        ))
    }));
    let cancellation = CancellationToken::new();
    let update = "studio has an older cagents. Update studio to review pull requests here.";
    let Err(GitHubError::Process(failure)) = older.review_context(&key(), &cancellation) else {
        panic!("an older device's answer is a refusal");
    };
    assert_eq!(failure.kind, ProcessFailureKind::Refused);
    assert!(!failure.started);
    assert_eq!(failure.to_string(), update);
    let git = older
        .remotes(Path::new("/srv/demo"), &cancellation)
        .unwrap_err();
    assert_eq!(git.to_string(), update);

    let lost = device(Arc::new(|_| Err("The device stopped answering".into())));
    assert!(matches!(
        lost.review_context(&key(), &cancellation),
        Err(GitHubError::Inspection(_))
    ));
    let viewed = lost.set_files_viewed(
        &key().repository,
        "PR_1",
        &["a.rs".into(), "b.rs".into()],
        true,
        &cancellation,
    );
    assert_eq!(viewed.len(), 2);
    assert!(
        viewed
            .iter()
            .all(|(_, outcome)| matches!(outcome, Err(GitHubError::Inspection(_)))),
        "a lost change may have been made"
    );
}

/// The window's review reaches the daemon's answer as text both ways, and
/// gets back what the service there returned, or why it refused.
#[test]
fn a_device_review_is_answered_by_the_devices_services() {
    let directory = tempfile::tempdir().unwrap();
    let checkout = std::fs::canonicalize(directory.path()).unwrap();
    for arguments in [
        &["init", "-q", "--template="][..],
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/octo-org/demo.git",
        ],
    ] {
        assert!(
            std::process::Command::new("git")
                .current_dir(&checkout)
                .args(arguments)
                .status()
                .unwrap()
                .success()
        );
    }
    let sent = Arc::new(std::sync::Mutex::new(Vec::new()));
    let transport: Transport = {
        let sent = sent.clone();
        Arc::new(move |request: RepositoryRequest| {
            let text = serde_json::to_string(&request).unwrap();
            sent.lock().unwrap().push(text.clone());
            let reply = super::super::run(
                serde_json::from_str(&text).unwrap(),
                &RepositoryService::system("git"),
                None,
                &CancellationToken::new(),
            )
            .map_err(|error| error.to_string())?;
            Ok(serde_json::from_str(&serde_json::to_string(&reply).unwrap()).unwrap())
        })
    };
    let review = DeviceReview::with_transport(checkout.clone(), None, transport);
    let cancellation = CancellationToken::new();
    let remotes = review.remotes(&checkout, &cancellation).unwrap();
    assert_eq!(remotes[0].name, "origin");
    // A path no forge reports is refused there, as a change never made.
    let outcome =
        review.set_file_viewed(&key().repository, "PR_1", "../outside", true, &cancellation);
    let Err(GitHubError::Process(failure)) = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(failure.kind, ProcessFailureKind::Refused);
    assert!(
        failure.message.contains("refused this request"),
        "{failure}"
    );
    // What crossed was typed values, not a command line.
    let sent = sent.lock().unwrap();
    assert!(
        sent.iter().all(|text| text.starts_with(r#"{"Review":"#)),
        "{sent:?}"
    );
    assert!(
        sent.iter()
            .all(|text| !text.contains("\"git\"") && !text.contains("\"gh\""))
    );
}
