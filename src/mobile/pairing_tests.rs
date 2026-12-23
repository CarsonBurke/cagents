use super::*;
use std::os::unix::fs::symlink;

const PHONE_KEY: [u8; 32] = [7; 32];
// Public half of a throwaway `ssh-keygen -t ecdsa -b 256` key.
const P256_PHONE_KEY: &str = "ecdsa-sha2-nistp256 AAAAE2VjZHNhLXNoYTItbmlzdHAyNTYAAAAIbmlzdHAyNTYAAABBBPZ/3vz2fVK4zzWECDFJC+0X3oyVBr3/8XbkI1/deqadFhu7oBg1JcMZy+WwDqw7HpYPFDqLcVmiuKMhsEZsRFc=";

fn phone_key() -> PublicKey {
    PublicKey::ed25519(&PHONE_KEY)
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().mode() & 0o777
}

#[test]
fn keys_round_trip_and_fingerprint_as_ssh_keygen_does() {
    // `ssh-keygen -lf` on this line prints this fingerprint.
    let line = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIJ6QFlFdL7Pg8Y/hI2km8NKJTUX2ybmLopqs+i19BSkc cagents-phone";
    let key = PublicKey::parse(line).unwrap();
    assert!(key.is_ed25519());
    assert_eq!(
        key.openssh(),
        line.rsplit_once(' ').unwrap().0,
        "re-encoding keeps the key"
    );
    assert_eq!(
        key.fingerprint(),
        "SHA256:QdRDOkOkinRMN6iOkTsRXSlWXP2FxchpGJAI6rxDlg4"
    );
    // A blob that names another type than the line does is refused.
    assert!(PublicKey::parse(&line.replace("ssh-ed25519 ", "ssh-rsa ")).is_none());
    assert!(PublicKey::parse("ssh-ed25519 not-base64").is_none());
}

#[test]
fn phones_are_the_bridge_lines_however_they_are_quoted() {
    let key = phone_key().openssh();
    let contents = format!(
        "# my keys\n\
         {key} laptop\n\
         command=\"/opt/cagents/bin/cagents daemon bridge --mobile\",restrict {key} Pixel 9\n\
         no-pty,no-port-forwarding,no-agent-forwarding,no-X11-forwarding,command=\"'/my dir/cagents' daemon bridge --mobile\" {key}\n\
         command=\"/x/cagents daemon bridge --mobile\" {key} open phone\n\
         command=\"/x/cagents daemon bridge\",restrict {key} desktop bridge\n\
         command=\"/x/cagents daemon bridge --mobile; sh\",restrict {key} sneaky\n\
         command=\"/x/cagents daemon bridge --mobile --start-work\",restrict {key} Pixel 10\n\
         command=\"/x/cagents daemon bridge --start-work --mobile\",restrict {key} reordered\n\
         command=\"/x/cagents daemon bridge --mobile --start-work --multiplex\",restrict {key} more\n\
         command=\"/x/cagents daemon bridge --mobile --phone SHA256:a+b/c\",restrict {key} Pixel 11\n\
         command=\"/x/cagents daemon bridge --mobile --phone\",restrict {key} nobody\n\
         command=\"/x/cagents daemon bridge --mobile --phone a --start-work\",restrict {key} both\n"
    );
    let phones = phones(&contents);
    let summary: Vec<_> = phones
        .iter()
        .map(|phone| (phone.name.as_str(), phone.restricted, phone.claim.clone()))
        .collect();
    assert_eq!(
        summary,
        [
            ("Pixel 9", true, Claim::Unnamed(Allowed::follow())),
            ("Phone", true, Claim::Unnamed(Allowed::follow())),
            ("open phone", false, Claim::Unnamed(Allowed::follow())),
            (
                "Pixel 10",
                true,
                Claim::Unnamed([Ability::StartWork].into_iter().collect())
            ),
            ("Pixel 11", true, Claim::Phone("SHA256:a+b/c".into())),
        ]
    );
    assert_eq!(
        phones[0].missing_executable.as_deref(),
        Some("/opt/cagents/bin/cagents")
    );
}

#[test]
fn device_names_keep_only_plain_text() {
    assert_eq!(device_name("  Pixel\t9 Pro  "), "Pixel 9 Pro");
    assert_eq!(device_name("a\nb\"c\\d$e"), "a bcde");
    assert_eq!(device_name(""), "Phone");
    assert_eq!(device_name("cagents-pairing-1234"), "Phone");
    assert_eq!(
        device_name(&"x".repeat(100)).len(),
        api::MAX_DEVICE_NAME_CHARS
    );
}

#[test]
fn commands_name_the_phone_and_quote_paths_only_when_they_must() {
    let key = phone_key();
    let bridge_command = |path| bridge_command(path, &key);
    let phone = key.fingerprint();
    assert_eq!(
        bridge_command(Path::new(
            "/home/a/.local/share/cagents-install/current/bin/cagents"
        ))
        .unwrap(),
        format!(
            "/home/a/.local/share/cagents-install/current/bin/cagents daemon bridge --mobile \
             --phone {phone}"
        )
    );
    assert_eq!(
        bridge_command(Path::new("/home/a b/cagents")).unwrap(),
        format!("'/home/a b/cagents' daemon bridge --mobile --phone {phone}")
    );
    for refused in [
        "/a'b/cagents",
        "/a\"b/cagents",
        "/a\\b/cagents",
        "/a\nb/cagents",
    ] {
        assert!(bridge_command(Path::new(refused)).is_err(), "{refused:?}");
    }
}

#[test]
fn adding_a_phone_creates_private_files_and_keeps_the_previous_contents() {
    let home = tempfile::tempdir().unwrap();
    let keys = AuthorizedKeys::in_home(home.path());
    assert_eq!(keys.phones().unwrap(), []);
    assert_eq!(keys.unwritable(), None, "a missing ~/.ssh is created");
    let command = "/x/cagents daemon bridge --mobile";
    assert_eq!(
        keys.add_phone(&phone_key(), "Pixel 9", command),
        Ok(Added::Added)
    );
    let ssh = home.path().join(".ssh");
    assert_eq!(mode(&ssh), 0o700);
    assert_eq!(mode(keys.path()), 0o600);
    let expected = format!(
        "command=\"{command}\",restrict {} Pixel 9\n",
        phone_key().openssh()
    );
    assert_eq!(keys.read().unwrap(), expected);
    assert!(!ssh.join(BACKUP_NAME).exists(), "nothing to back up yet");

    // The same key again changes nothing.
    assert_eq!(
        keys.add_phone(&phone_key(), "Pixel 9 again", command),
        Ok(Added::AlreadyPaired)
    );
    assert_eq!(keys.read().unwrap(), expected);

    // A file without a final newline gains one before the new line.
    fs::write(keys.path(), "ssh-ed25519 AAAA other").unwrap();
    keys.add_phone(&phone_key(), "Pixel", command).unwrap();
    assert!(
        keys.read()
            .unwrap()
            .starts_with("ssh-ed25519 AAAA other\ncommand=")
    );
    assert_eq!(
        fs::read_to_string(ssh.join(BACKUP_NAME)).unwrap(),
        "ssh-ed25519 AAAA other"
    );
    assert_eq!(mode(&ssh.join(BACKUP_NAME)), 0o600);

    keys.remove_phone(&phone_key()).unwrap();
    assert_eq!(keys.read().unwrap(), "ssh-ed25519 AAAA other\n");
}

#[test]
fn a_phone_paired_before_its_line_named_it_is_paired_again_in_place() {
    let scene = scene();
    let key = phone_key();
    let older = "/x/cagents daemon bridge --mobile --start-work";
    let command = &bridge_command(Path::new("/x/cagents"), &key).unwrap();
    // The pairing's own one-time line, which allowing removes.
    let pairing_line = scene.keys.read().unwrap();
    assert!(!pairing_line.is_empty());
    fs::write(
        scene.keys.path(),
        format!(
            "ssh-ed25519 AAAA laptop\n\
             command=\"{older}\",restrict {} Pixel 9\n\
             {pairing_line}\
             # after\n",
            key.openssh()
        ),
    )
    .unwrap();
    let phones = scene.keys.phones().unwrap();
    assert_eq!(phones.len(), 1);
    assert_eq!(
        phones[0].claim,
        Claim::Unnamed([Ability::StartWork].into_iter().collect())
    );
    let generation = scene.keys.prepare_notification_phone(&key).unwrap();

    let request = Request {
        key: key.clone(),
        name: "Another name".into(),
    };
    record_request(&scene.pairing.directory, &key, &request.name).unwrap();
    assert_eq!(scene.pairing.allow(&request, command), Ok(Added::Renewed));
    assert_eq!(
        scene.keys.read().unwrap(),
        format!(
            "ssh-ed25519 AAAA laptop\n\
             command=\"{command}\",restrict {} Pixel 9 [cagents-notify:{generation}]\n\
             # after\n",
            key.openssh()
        ),
        "the line keeps its place, name and notification consent"
    );
    let phones = scene.keys.phones().unwrap();
    assert_eq!(phones.len(), 1);
    assert_eq!(phones[0].claim, Claim::Phone(key.fingerprint()));
    assert_eq!(
        scene.keys.phone_generation(&key.fingerprint()).unwrap(),
        Some(generation)
    );
    assert_eq!(
        scene.keys.add_phone(&key, "Pixel 9", command),
        Ok(Added::AlreadyPaired)
    );

    // Either form is a phone the person can remove.
    scene.keys.remove_phone(&key).unwrap();
    assert_eq!(
        scene.keys.read().unwrap(),
        "ssh-ed25519 AAAA laptop\n# after\n"
    );
}

#[test]
fn only_a_phone_still_paired_is_renewed() {
    let home = tempfile::tempdir().unwrap();
    let keys = AuthorizedKeys::in_home(home.path());
    let key = phone_key();
    let cli = Path::new("/x/cagents");
    assert!(keys.renew_phone(&key, cli).is_err());
    assert_eq!(keys.phones().unwrap(), []);
    // It keeps the cagents its line runs, such as a wrapper, while it's there.
    let own = home.path().join("cagents");
    fs::write(&own, "").unwrap();
    for (runs, renewed) in [
        (own.as_path(), own.as_path()),
        (Path::new("/gone/cagents"), cli),
    ] {
        let older = format!("{} daemon bridge --mobile", runs.display());
        keys.add_phone(&key, "Pixel 9", &older).unwrap();
        keys.renew_phone(&key, cli).unwrap();
        let phones = keys.phones().unwrap();
        assert_eq!(phones.len(), 1);
        assert_eq!(phones[0].name, "Pixel 9");
        assert_eq!(phones[0].claim, Claim::Phone(key.fingerprint()));
        assert!(
            keys.read()
                .unwrap()
                .contains(&bridge_command(renewed, &key).unwrap())
        );
        keys.remove_phone(&key).unwrap();
    }
}

#[test]
fn a_line_that_already_names_its_phone_needs_no_change_to_a_linked_file() {
    let home = tempfile::tempdir().unwrap();
    let keys = AuthorizedKeys::in_home(home.path());
    let key = phone_key();
    let cli = home.path().join("cagents");
    fs::write(&cli, "").unwrap();
    let managed = home.path().join("managed_keys");
    let manage = || {
        fs::rename(keys.path(), &managed).unwrap();
        std::os::unix::fs::symlink(&managed, keys.path()).unwrap();
    };
    keys.add_phone(&key, "Pixel 9", &bridge_command(&cli, &key).unwrap())
        .unwrap();
    manage();
    keys.renew_phone(&key, &cli).unwrap();
    // One that needs a change says so.
    fs::remove_file(keys.path()).unwrap();
    let older = format!("{} daemon bridge --mobile", cli.display());
    keys.add_phone(&key, "Pixel 9", &older).unwrap();
    manage();
    assert!(keys.renew_phone(&key, &cli).is_err());
}

#[test]
fn renewing_a_phone_keeps_what_was_added_to_its_line_by_hand() {
    let key = phone_key().openssh();
    let older = "/x/cagents daemon bridge --mobile";
    let command = "/x/cagents daemon bridge --mobile --start-work";
    let generation = "[cagents-notify:6f1c1c2e-8f0a-4f5e-9a1b-3c2d4e5f6a7b]";
    let contents = format!(
        "# mine\n\
         from=\"100.64.0.0/10\",command=\"{older}\",restrict,expiry-time=\"20300101\" {key} my  phone {generation}\r\n\
         ssh-ed25519 AAAA laptop\n"
    );
    let (renewed, added) =
        authorize_phone(&contents, &phone_key(), "Ignored", command, false).unwrap();
    assert_eq!(added, Added::Renewed);
    assert_eq!(
        renewed,
        format!(
            "# mine\n\
             from=\"100.64.0.0/10\",command=\"{command}\",restrict,expiry-time=\"20300101\" {key} my  phone {generation}\r\n\
             ssh-ed25519 AAAA laptop\n"
        )
    );
    assert_eq!(
        authorize_phone(&renewed, &phone_key(), "Ignored", command, false).unwrap(),
        (renewed.clone(), Added::AlreadyPaired)
    );

    // A line that wasn't restricted is restricted as it is renewed.
    let open = format!("command=\"{older}\" {key} open phone\n");
    assert_eq!(
        authorize_phone(&open, &phone_key(), "Ignored", command, false).unwrap(),
        (
            format!("command=\"{command}\",restrict {key} open phone\n"),
            Added::Renewed
        )
    );
    // As is one that already runs this command.
    let open = format!("command=\"{command}\" {key} open phone\n");
    assert_eq!(
        authorize_phone(&open, &phone_key(), "Ignored", command, false)
            .unwrap()
            .0,
        format!("command=\"{command}\",restrict {key} open phone\n")
    );
}

#[test]
fn a_key_with_other_access_is_not_paired_again() {
    let home = tempfile::tempdir().unwrap();
    let keys = AuthorizedKeys::in_home(home.path());
    fs::create_dir(home.path().join(".ssh")).unwrap();
    fs::set_permissions(home.path().join(".ssh"), fs::Permissions::from_mode(0o700)).unwrap();
    let unrestricted = format!("{} laptop\n", phone_key().openssh());
    fs::write(keys.path(), &unrestricted).unwrap();
    assert!(
        keys.add_phone(&phone_key(), "Pixel", "/x/cagents daemon bridge --mobile")
            .is_err()
    );
    keys.remove_phone(&phone_key()).unwrap();
    assert_eq!(keys.read().unwrap(), unrestricted, "only bridge lines go");
}

#[test]
fn files_that_something_else_manages_are_left_alone() {
    let home = tempfile::tempdir().unwrap();
    let keys = AuthorizedKeys::in_home(home.path());
    let ssh = home.path().join(".ssh");
    fs::create_dir(&ssh).unwrap();
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700)).unwrap();
    let managed = home.path().join("managed");
    fs::write(&managed, "").unwrap();
    symlink(&managed, keys.path()).unwrap();
    assert!(keys.unwritable().unwrap().contains("is a link"));
    assert!(
        keys.add_phone(&phone_key(), "Pixel", "/x/cagents daemon bridge --mobile")
            .is_err()
    );
    assert_eq!(fs::read_to_string(&managed).unwrap(), "");

    fs::remove_file(keys.path()).unwrap();
    fs::write(keys.path(), "").unwrap();
    fs::set_permissions(keys.path(), fs::Permissions::from_mode(0o620)).unwrap();
    assert!(keys.unwritable().is_some(), "a group-writable file");
    fs::set_permissions(keys.path(), fs::Permissions::from_mode(0o600)).unwrap();
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o770)).unwrap();
    assert!(keys.unwritable().is_some(), "a group-writable ~/.ssh");
}

struct Scene {
    _home: tempfile::TempDir,
    runtime: tempfile::TempDir,
    keys: AuthorizedKeys,
    pairing: Pairing,
    now: SystemTime,
}

fn scene() -> Scene {
    let home = tempfile::tempdir().unwrap();
    let runtime = tempfile::tempdir().unwrap();
    let keys = AuthorizedKeys::in_home(home.path());
    let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
    let pairing =
        Pairing::start(keys.clone(), Path::new("/x/cagents"), runtime.path(), now).unwrap();
    Scene {
        _home: home,
        runtime,
        keys,
        pairing,
        now,
    }
}

fn request_line() -> Vec<u8> {
    request_line_for(&phone_key())
}

fn request_line_for(key: &PublicKey) -> Vec<u8> {
    serde_json::to_vec(&api::PairClientLine::Pair(api::PairRequest {
        key: format!("{} ignored comment", key.openssh()),
        name: "Pixel\n9".into(),
    }))
    .unwrap()
}

/// Run the bridge's side on its own thread, as sshd would.
fn bridge(
    scene: &Scene,
    first: Option<Vec<u8>>,
) -> (
    mpsc::Sender<io::Result<Vec<u8>>>,
    std::thread::JoinHandle<(api::PairServerLine, Vec<u8>)>,
) {
    let (send, input) = mpsc::channel();
    if let Some(first) = first {
        send.send(Ok(first)).unwrap();
    }
    let directory = scene.pairing.directory.clone();
    let now = scene.now;
    let thread = std::thread::spawn(move || {
        let mut output = Vec::new();
        let reply = pair(&directory, &input, move || now, &mut output);
        (reply, output)
    });
    (send, thread)
}

fn wait_for_request(scene: &Scene) -> Request {
    for _ in 0..500 {
        if let Progress::Requested(request) = scene.pairing.progress(scene.now).unwrap() {
            return request;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("the bridge never recorded the request");
}

#[test]
fn a_pairing_authorizes_a_one_time_key_for_the_pairing_command_alone() {
    let scene = scene();
    let contents = scene.keys.read().unwrap();
    let line = contents.lines().next().unwrap();
    let parsed = parse_line(line).unwrap();
    assert!(is_pairing_line(&parsed));
    assert!(parsed.restricted());
    // sshd stops taking the key two minutes after the code expires, in UTC
    // whatever the desktop's time zone.
    assert_eq!(
        parsed.option("expiry-time").unwrap().1.as_deref(),
        Some("202701150807Z")
    );
    assert_eq!(
        parsed.command().unwrap(),
        [
            "/x/cagents",
            "daemon",
            "bridge",
            "--pair",
            scene.pairing.directory.to_str().unwrap()
        ]
    );
    assert_eq!(phones(&contents), [], "a pairing key isn't a phone");
    assert_eq!(mode(&scene.pairing.directory), 0o700);

    let code = url::Url::parse(&scene.pairing.code(&Connect {
        name: "workstation".into(),
        user: "person".into(),
        port: 22,
        host_key: Some("SHA256:abc+/".into()),
        hosts: vec!["workstation.example.ts.net".into(), "10.0.0.2".into()],
    }))
    .unwrap();
    assert_eq!(code.scheme(), "cagents-mobile");
    assert_eq!(code.host_str(), Some("pair"));
    let pairs: Vec<(String, String)> = code.query_pairs().into_owned().collect();
    let value = |name: &str| -> Vec<&str> {
        pairs
            .iter()
            .filter(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
            .collect()
    };
    assert_eq!(value("v"), ["1"]);
    assert_eq!(value("hostkey"), ["SHA256:abc+/"]);
    assert_eq!(value("host"), ["workstation.example.ts.net", "10.0.0.2"]);
    assert_eq!(value("expires"), ["1800000300"]);
    // The seed in the code is the key the line authorizes.
    let seed: [u8; 32] = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(value("key")[0])
        .unwrap()
        .try_into()
        .unwrap();
    let public = ed25519_dalek::SigningKey::from_bytes(&seed)
        .verifying_key()
        .to_bytes();
    assert_eq!(parsed.key, PublicKey::ed25519(&public));
}

/// The app's parser reads this same file (`mobile/shared`'s
/// `RecordedPairingCodeTest`), so a change to how codes are written shows up
/// on both sides.
#[test]
fn the_code_is_the_one_recorded_for_the_app() {
    let mut scene = scene();
    scene.pairing.seed = std::array::from_fn(|index| index as u8);
    let code = scene.pairing.code(&Connect {
        name: "Büro station".into(),
        user: "person".into(),
        port: 2222,
        host_key: Some("SHA256:uNiVztksCs+hcc0u9e8BujQXVUpKZIDTMczCvj3t/2s".into()),
        hosts: vec![
            "workstation.tail1234.ts.net".into(),
            "100.101.102.103".into(),
            "192.168.1.20".into(),
        ],
    });
    assert_eq!(
        code,
        include_str!("../../crates/mobile-api/fixtures/pairing-code-v1.txt").trim_end()
    );
}

#[test]
fn allowing_a_phone_swaps_the_one_time_key_for_the_phones_own() {
    let p256 = PublicKey::parse(P256_PHONE_KEY).unwrap();
    assert!(!p256.is_ed25519());
    assert_eq!(
        p256.fingerprint(),
        "SHA256:ceCoF8sDYtCjhYrafDedqwRVrZTQefFMjdHyOFhJN10"
    );
    for key in [phone_key(), p256] {
        assert_restricted_pairing(key);
    }
}

fn assert_restricted_pairing(key: PublicKey) {
    let scene = scene();
    assert_eq!(
        scene.pairing.progress(scene.now).unwrap(),
        Progress::Waiting
    );
    let (_input, bridge) = bridge(&scene, Some(request_line_for(&key)));
    let request = wait_for_request(&scene);
    assert_eq!(request.key, key);
    assert_eq!(request.name, "Pixel 9");
    assert_eq!(
        scene
            .pairing
            .allow(&request, "/x/cagents daemon bridge --mobile"),
        Ok(Added::Added)
    );
    let (reply, output) = bridge.join().unwrap();
    assert!(matches!(reply, api::PairServerLine::Paired(_)), "{reply:?}");
    assert_eq!(output, b"{\"type\":\"pair_waiting\"}\n");
    assert_eq!(
        scene.keys.read().unwrap(),
        format!(
            "command=\"/x/cagents daemon bridge --mobile\",restrict {} Pixel 9\n",
            key.openssh()
        )
    );
    assert!(!scene.pairing.directory.exists(), "the bridge cleaned up");
    // The backup never holds a one-time key.
    let backup = scene.keys.path().with_file_name(BACKUP_NAME);
    assert!(!backup.exists() || !fs::read_to_string(backup).unwrap().contains("pairing"));
}

#[test]
fn p256_requires_the_right_curve_a_complete_point_and_no_trailing_data() {
    let valid = PublicKey::parse(P256_PHONE_KEY).unwrap();
    let curve = 4 + ECDSA_P256.len() + 4;
    let point_len = curve + b"nistp256".len();
    let point = point_len + 4;
    let change = |edit: fn(&mut Vec<u8>)| {
        let mut blob = valid.blob.clone();
        edit(&mut blob);
        blob
    };
    let mut wrong_curve = valid.blob.clone();
    wrong_curve[curve..point_len].copy_from_slice(b"nistp384");
    let mut wrong_length = valid.blob.clone();
    wrong_length[point_len..point].copy_from_slice(&u32::MAX.to_be_bytes());
    let mut wrong_format = valid.blob.clone();
    wrong_format[point] = 0x02;
    let mut off_curve = valid.blob.clone();
    off_curve[point + 1..].fill(0);

    let scene = scene();
    let contents = scene.keys.read().unwrap();
    for blob in [
        wrong_curve,
        wrong_length,
        wrong_format,
        off_curve,
        change(|blob| {
            blob.pop();
        }),
        change(|blob| blob.push(0)),
    ] {
        let key = PublicKey {
            kind: ECDSA_P256.into(),
            blob,
        };
        let (send, input) = mpsc::channel();
        send.send(Ok(request_line_for(&key))).unwrap();
        assert_eq!(
            pair(
                &scene.pairing.directory,
                &input,
                || scene.now,
                &mut Vec::new()
            ),
            pair_error(INVALID_PHONE_KEY)
        );
        let request = Request {
            key,
            name: "Phone".into(),
        };
        assert_eq!(
            scene
                .pairing
                .allow(&request, "/x/cagents daemon bridge --mobile"),
            Err(INVALID_PHONE_KEY.into())
        );
    }
    assert_eq!(
        scene.pairing.progress(scene.now).unwrap(),
        Progress::Waiting
    );
    assert_eq!(scene.keys.read().unwrap(), contents);
}

#[test]
fn declining_or_cancelling_tells_the_phone_and_removes_the_key() {
    for (outcome, expected) in [
        (Outcome::Declined, "pair_declined"),
        (Outcome::Cancelled, "pair_error"),
    ] {
        let scene = scene();
        let (_input, bridge) = bridge(&scene, Some(request_line()));
        wait_for_request(&scene);
        scene.pairing.finish(outcome).unwrap();
        let (reply, _) = bridge.join().unwrap();
        assert!(
            serde_json::to_string(&reply).unwrap().contains(expected),
            "{reply:?}"
        );
        assert_eq!(scene.keys.read().unwrap(), "");
    }
}

#[test]
fn a_phone_that_hangs_up_withdraws_its_request() {
    let scene = scene();
    let (input, bridge) = bridge(&scene, Some(request_line()));
    wait_for_request(&scene);
    drop(input);
    let (reply, _) = bridge.join().unwrap();
    assert!(matches!(reply, api::PairServerLine::PairError(_)));
    assert_eq!(
        scene.pairing.progress(scene.now).unwrap(),
        Progress::Withdrawn
    );
    scene.pairing.finish(Outcome::Cancelled).unwrap();
    assert_eq!(scene.keys.read().unwrap(), "");
    assert!(!scene.pairing.directory.exists());
}

#[test]
fn a_request_nobody_answered_in_time_is_told_apart_from_a_phone_that_hung_up() {
    let scene = scene();
    // As the bridge leaves it when its decision window runs out.
    fs::write(scene.pairing.directory.join(WITHDRAWN), UNANSWERED).unwrap();
    assert_eq!(
        scene.pairing.progress(scene.now).unwrap(),
        Progress::Unanswered
    );
    fs::write(scene.pairing.directory.join(WITHDRAWN), "").unwrap();
    assert_eq!(
        scene.pairing.progress(scene.now).unwrap(),
        Progress::Withdrawn
    );
}

#[test]
fn a_code_works_once_and_only_until_it_expires() {
    let scene = scene();
    let (_first, bridge_one) = bridge(&scene, Some(request_line()));
    wait_for_request(&scene);
    let (_second, bridge_two) = bridge(&scene, Some(request_line()));
    let (reply, _) = bridge_two.join().unwrap();
    assert!(
        serde_json::to_string(&reply)
            .unwrap()
            .contains("already used"),
        "{reply:?}"
    );
    scene.pairing.finish(Outcome::Cancelled).unwrap();
    bridge_one.join().unwrap();

    let expiring = self::scene();
    let (send, input) = mpsc::channel();
    send.send(Ok(request_line())).unwrap();
    let later = expiring.now + PAIRING_LIFETIME;
    let reply = pair(
        &expiring.pairing.directory,
        &input,
        || later,
        &mut Vec::new(),
    );
    assert_eq!(reply, pair_error(EXPIRED));
    assert_eq!(expiring.pairing.progress(later).unwrap(), Progress::Expired);
}

#[test]
fn unsupported_keys_and_malformed_requests_are_refused() {
    let scene = scene();
    for line in [
        br#"{"type":"pair","key":"ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAABAQ","name":"x"}"#.to_vec(),
        b"not json".to_vec(),
    ] {
        let (send, input) = mpsc::channel();
        send.send(Ok(line)).unwrap();
        let reply = pair(
            &scene.pairing.directory,
            &input,
            || scene.now,
            &mut Vec::new(),
        );
        assert!(matches!(reply, api::PairServerLine::PairError(_)));
    }
    assert_eq!(
        scene.pairing.progress(scene.now).unwrap(),
        Progress::Waiting
    );
}

#[test]
fn a_directory_that_isnt_a_private_pairing_is_refused() {
    let scene = scene();
    fs::set_permissions(&scene.pairing.directory, fs::Permissions::from_mode(0o755)).unwrap();
    let (_send, input) = mpsc::channel();
    let reply = pair(
        &scene.pairing.directory,
        &input,
        || scene.now,
        &mut Vec::new(),
    );
    assert!(
        serde_json::to_string(&reply)
            .unwrap()
            .contains("isn't valid"),
        "{reply:?}"
    );
}

#[test]
fn leftover_pairings_are_removed_once_they_expire() {
    let scene = scene();
    let phone = format!(
        "command=\"/x/cagents daemon bridge --mobile\",restrict {} Pixel\n",
        phone_key().openssh()
    );
    let contents = format!("{phone}{}", scene.keys.read().unwrap());
    fs::write(scene.keys.path(), &contents).unwrap();
    // Another window's pairing, still under way, is kept.
    assert_eq!(
        remove_stale_pairings(&scene.keys, scene.runtime.path(), scene.now),
        Ok(0)
    );
    assert_eq!(scene.keys.read().unwrap(), contents);
    assert!(scene.pairing.directory.exists());
    let later = scene.now + PAIRING_LIFETIME;
    assert_eq!(
        remove_stale_pairings(&scene.keys, scene.runtime.path(), later),
        Ok(1)
    );
    assert_eq!(scene.keys.read().unwrap(), phone);
    assert!(!scene.pairing.directory.exists());
    assert_eq!(
        remove_stale_pairings(&scene.keys, scene.runtime.path(), later),
        Ok(0)
    );
}

#[test]
fn a_phone_that_scans_late_still_gets_the_answer() {
    let scene = scene();
    // The phone uses the code a second before it expires, and the person
    // answers four minutes later.
    let used = scene.now + PAIRING_LIFETIME - Duration::from_secs(1);
    let clock = std::sync::Arc::new(std::sync::Mutex::new(used));
    let (send, input) = mpsc::channel();
    send.send(Ok(request_line())).unwrap();
    let directory = scene.pairing.directory.clone();
    let bridge_clock = clock.clone();
    let bridge = std::thread::spawn(move || {
        pair(
            &directory,
            &input,
            move || *bridge_clock.lock().unwrap(),
            &mut Vec::new(),
        )
    });
    let request = wait_for_request(&scene);
    *clock.lock().unwrap() = used + Duration::from_secs(4 * 60);
    // Another window's sweep meanwhile keeps the pairing the phone waits on.
    remove_stale_pairings(
        &scene.keys,
        scene.runtime.path(),
        used + Duration::from_secs(4 * 60),
    )
    .unwrap();
    assert!(scene.pairing.directory.exists());
    scene
        .pairing
        .allow(&request, "/x/cagents daemon bridge --mobile")
        .unwrap();
    assert!(matches!(
        bridge.join().unwrap(),
        api::PairServerLine::Paired(_)
    ));
    drop(send);
}

#[test]
fn a_concurrent_edit_by_another_tool_is_kept() {
    let home = tempfile::tempdir().unwrap();
    let keys = AuthorizedKeys::in_home(home.path());
    fs::create_dir(home.path().join(".ssh")).unwrap();
    fs::set_permissions(home.path().join(".ssh"), fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(keys.path(), "ssh-ed25519 AAAA first\n").unwrap();
    let mut calls = 0;
    keys.edit(|current| {
        calls += 1;
        if calls == 1 {
            // Something else appends while cagents works on what it read.
            let mut file = fs::OpenOptions::new()
                .append(true)
                .open(keys.path())
                .unwrap();
            file.write_all(b"ssh-ed25519 BBBB second\n").unwrap();
        }
        Ok((Some(format!("{current}ours\n")), ()))
    })
    .unwrap();
    assert_eq!(calls, 2);
    assert_eq!(
        keys.read().unwrap(),
        "ssh-ed25519 AAAA first\nssh-ed25519 BBBB second\nours\n"
    );
}

#[test]
fn another_machines_pairing_lines_are_left_to_it() {
    let scene = scene();
    // The same home on another machine, with its own runtime directory.
    let elsewhere = format!(
        "expiry-time=\"202001010000Z\",command=\"/x/cagents daemon bridge --pair /run/user/9/{PAIRINGS}/00\",restrict {} {PAIRING_COMMENT}00\n",
        PublicKey::ed25519(&[9; 32]).openssh()
    );
    let contents = format!("{elsewhere}{}", scene.keys.read().unwrap());
    fs::write(scene.keys.path(), &contents).unwrap();
    let later = scene.now + PAIRING_LIFETIME;
    assert_eq!(
        remove_stale_pairings(&scene.keys, scene.runtime.path(), later),
        Ok(1)
    );
    assert_eq!(scene.keys.read().unwrap(), elsewhere);
}

#[test]
fn pairing_topics_stay_private_and_rotate_after_revocation() {
    let scene = scene();
    let key = phone_key();
    let request = Request {
        key: key.clone(),
        name: "Fixture phone".into(),
    };
    let command = "/x/cagents daemon bridge --mobile";
    let fingerprint = key.fingerprint();
    let server = url::Url::parse("https://ntfy.sh").unwrap();
    let other = url::Url::parse("https://relay.example.org").unwrap();
    record_request(&scene.pairing.directory, &key, &request.name).unwrap();
    assert_eq!(scene.pairing.allow(&request, command), Ok(Added::Added));
    let generation = scene.keys.prepare_notification_phone(&key).unwrap();
    let topic = scene
        .keys
        .notification_topic(&fingerprint, generation, &server)
        .unwrap();
    assert_eq!(topic.len(), 32);
    assert!(
        scene
            .keys
            .notification_topic(&fingerprint, generation, &other)
            .is_ok_and(|actual| actual != topic)
    );
    let path = scene.keys.topic_path(&key).unwrap();
    assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
    assert_eq!(
        fs::metadata(path.parent().unwrap()).unwrap().mode() & 0o777,
        0o700
    );
    assert!(!scene.keys.read().unwrap().contains(&topic));
    assert_eq!(
        fs::read_to_string(scene.pairing.directory.join(DECISION)).unwrap(),
        Outcome::Allowed.word()
    );

    assert_eq!(
        scene.pairing.allow(&request, command),
        Ok(Added::AlreadyPaired)
    );
    assert!(
        scene
            .keys
            .notification_topic(&fingerprint, generation, &server)
            .is_ok_and(|actual| actual == topic)
    );
    scene.keys.remove_phone(&key).unwrap();
    assert!(
        scene
            .keys
            .notification_topic(&fingerprint, generation, &server)
            .is_err()
    );
    assert!(!path.exists());

    let new_pairing = Pairing::start(
        scene.keys.clone(),
        Path::new("/x/cagents"),
        scene.runtime.path(),
        scene.now,
    )
    .unwrap();
    assert_eq!(new_pairing.allow(&request, command), Ok(Added::Added));
    assert!(
        scene
            .keys
            .notification_topic(&fingerprint, generation, &server)
            .is_err()
    );
    let new_generation = scene.keys.prepare_notification_phone(&key).unwrap();
    assert_ne!(new_generation, generation);
    assert!(
        scene
            .keys
            .notification_topic(&fingerprint, new_generation, &server)
            .is_ok_and(|actual| actual != topic)
    );
}

#[test]
fn ssh_pairing_succeeds_when_optional_topic_storage_is_unavailable() {
    let scene = scene();
    let request = Request {
        key: phone_key(),
        name: "Fixture phone".into(),
    };
    let topic = scene.keys.topic_path(&request.key).unwrap();
    fs::write(topic.parent().unwrap(), "blocks the optional directory").unwrap();
    record_request(&scene.pairing.directory, &request.key, &request.name).unwrap();

    assert_eq!(
        scene
            .pairing
            .allow(&request, "/x/cagents daemon bridge --mobile"),
        Ok(Added::Added)
    );
    let phones = scene.keys.phones().unwrap();
    assert_eq!(phones.len(), 1);
    assert!(phones[0].restricted);
    assert_eq!(phones[0].key, request.key);
    assert_eq!(
        fs::read_to_string(scene.pairing.directory.join(DECISION)).unwrap(),
        Outcome::Allowed.word()
    );
}

#[test]
fn legacy_ssh_repairing_invalidates_relay_consent_even_with_the_same_key() {
    let scene = scene();
    let key = phone_key();
    let fingerprint = key.fingerprint();
    let command = "/x/cagents daemon bridge --mobile";
    scene
        .keys
        .add_phone(&key, "Fixture phone", command)
        .unwrap();
    let legacy_authorization = scene.keys.read().unwrap();
    let original_phones = scene.keys.phones().unwrap();
    let path = scene.keys.topic_path(&key).unwrap();
    let server = url::Url::parse("https://ntfy.sh").unwrap();
    let generation = scene.keys.prepare_notification_phone(&key).unwrap();
    assert_eq!(scene.keys.phones().unwrap(), original_phones);
    assert_eq!(
        scene.keys.prepare_notification_phone(&key).unwrap(),
        generation
    );
    let topic = scene
        .keys
        .notification_topic(&fingerprint, generation, &server)
        .unwrap();
    let private_record = fs::read(&path).unwrap();

    // Older versions replace the authorization and leave relay files alone.
    fs::write(scene.keys.path(), legacy_authorization).unwrap();
    assert_eq!(fs::read(&path).unwrap(), private_record);
    assert!(
        scene
            .keys
            .notification_topic(&fingerprint, generation, &server)
            .is_err()
    );

    let replacement = scene.keys.prepare_notification_phone(&key).unwrap();
    assert_ne!(replacement, generation);
    assert!(
        scene
            .keys
            .notification_topic(&fingerprint, generation, &server)
            .is_err()
    );
    assert_ne!(
        scene
            .keys
            .notification_topic(&fingerprint, replacement, &server)
            .unwrap(),
        topic
    );
    assert_eq!(scene.keys.phones().unwrap(), original_phones);
}

#[test]
fn a_topic_saved_before_a_failed_authorization_edit_cannot_be_used() {
    let scene = scene();
    let key = phone_key();
    let fingerprint = key.fingerprint();
    let server = url::Url::parse("https://ntfy.sh").unwrap();
    scene
        .keys
        .add_phone(&key, "Fixture phone", "/x/cagents daemon bridge --mobile")
        .unwrap();
    let unmarked = scene.keys.read().unwrap();
    let old = scene.keys.prepare_notification_phone(&key).unwrap();
    assert!(
        scene
            .keys
            .notification_topic(&fingerprint, old, &server)
            .is_ok()
    );

    // A same-key re-pair by an older version leaves the old topic on disk.
    fs::write(scene.keys.path(), &unmarked).unwrap();
    let backup = scene.keys.directory().join(BACKUP_NAME);
    fs::remove_file(&backup).unwrap();
    fs::create_dir(&backup).unwrap();
    let refusal = scene.keys.prepare_notification_phone(&key).unwrap_err();
    assert!(refusal.starts_with("Couldn't back up "), "{refusal}");
    let (uncommitted, _) = scene.keys.read_topic(&key).unwrap();
    assert_ne!(old, uncommitted);
    assert_eq!(scene.keys.read().unwrap(), unmarked);
    for generation in [old, uncommitted] {
        assert_eq!(
            scene
                .keys
                .notification_topic_for_selection(&fingerprint, Some(generation), &server),
            Err(NotificationTopicError::ConsentOutdated)
        );
    }

    fs::remove_dir(&backup).unwrap();
    let selected = scene.keys.prepare_notification_phone(&key).unwrap();
    assert_ne!(selected, uncommitted);
    assert!(
        scene
            .keys
            .notification_topic(&fingerprint, selected, &server)
            .is_ok()
    );
}

#[test]
fn private_topic_refuses_a_symlink_or_world_readable_file() {
    let scene = scene();
    let key = phone_key();
    let request = Request {
        key: key.clone(),
        name: "Fixture phone".into(),
    };
    scene
        .pairing
        .allow(&request, "/x/cagents daemon bridge --mobile")
        .unwrap();
    let generation = scene.keys.prepare_notification_phone(&key).unwrap();
    let path = scene.keys.topic_path(&key).unwrap();
    let server = url::Url::parse("https://ntfy.sh").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(
        scene
            .keys
            .notification_topic(&key.fingerprint(), generation, &server)
            .is_err()
    );
    let moved = path.with_extension("moved");
    fs::rename(&path, &moved).unwrap();
    fs::set_permissions(&moved, fs::Permissions::from_mode(0o600)).unwrap();
    std::os::unix::fs::symlink(moved, path).unwrap();
    assert!(
        scene
            .keys
            .notification_topic(&key.fingerprint(), generation, &server)
            .is_err()
    );
}
