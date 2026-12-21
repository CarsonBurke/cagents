//! libcosmic's real file dialogs against a fake portal FileChooser on a
//! private session bus, read the way ceditor reads them.
use super::{chosen_path, chosen_save_path};
use cosmic::dialog::file_chooser::{Error, open, save};
use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::Mutex,
};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

/// How the fake portal answers one request. Response codes are those of
/// `org.freedesktop.portal.Request.Response`: 0 chose, 1 pressed Cancel, and
/// 2 ended the interaction some other way, as Escape and closing GTK's
/// chooser do.
enum Answer {
    Respond(u32, &'static [&'static str]),
    /// The portal could not show a dialog.
    Fail,
}

struct FileChooser {
    answers: Mutex<VecDeque<Answer>>,
}

#[zbus::interface(name = "org.freedesktop.portal.FileChooser")]
impl FileChooser {
    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        4
    }

    async fn open_file(
        &self,
        _parent_window: &str,
        _title: &str,
        options: HashMap<String, OwnedValue>,
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        self.answer(&options, &header, connection).await
    }

    async fn save_file(
        &self,
        _parent_window: &str,
        _title: &str,
        options: HashMap<String, OwnedValue>,
        #[zbus(header)] header: zbus::message::Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        self.answer(&options, &header, connection).await
    }
}

impl FileChooser {
    /// Replies with the request object the caller already watches, named
    /// from its unique name and `handle_token`, and sends the next answer
    /// there.
    async fn answer(
        &self,
        options: &HashMap<String, OwnedValue>,
        header: &zbus::message::Header<'_>,
        connection: &zbus::Connection,
    ) -> zbus::fdo::Result<OwnedObjectPath> {
        let answer = self.answers.lock().unwrap().pop_front();
        let Some(Answer::Respond(code, uris)) = answer else {
            return Err(zbus::fdo::Error::Failed("no file chooser".into()));
        };
        let token = options["handle_token"]
            .try_clone()
            .and_then(String::try_from)
            .map_err(zbus::Error::from)?;
        let sender = header.sender().expect("a method call names its sender");
        let request = OwnedObjectPath::try_from(format!(
            "/org/freedesktop/portal/desktop/request/{}/{token}",
            sender.trim_start_matches(':').replace('.', "_")
        ))
        .map_err(zbus::Error::from)?;
        let results = HashMap::from([("uris", Value::from(uris.to_vec()))]);
        connection
            .emit_signal(
                Some(sender.as_str()),
                request.as_str(),
                "org.freedesktop.portal.Request",
                "Response",
                &(code, results),
            )
            .await?;
        Ok(request)
    }
}

#[test]
fn portal_dialogs_read_a_dismissal_as_a_cancel() {
    if cagents::test_fixture::private_session_bus_case(
        concat!(
            module_path!(),
            "::portal_dialogs_read_a_dismissal_as_a_cancel"
        ),
        &[],
    ) {
        return;
    }
    let answers = [
        Answer::Respond(1, &[]),
        Answer::Respond(2, &[]),
        Answer::Respond(0, &[]),
        Answer::Respond(0, &["file:///workspace/a.rs"]),
        Answer::Respond(0, &["https://example.com/a.rs"]),
        Answer::Fail,
        Answer::Respond(1, &[]),
        Answer::Respond(2, &[]),
        Answer::Respond(0, &["file:///workspace/b.rs"]),
        Answer::Fail,
    ];
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let _portal = zbus::connection::Builder::session()
                .unwrap()
                .name("org.freedesktop.portal.Desktop")
                .unwrap()
                .serve_at(
                    "/org/freedesktop/portal/desktop",
                    FileChooser {
                        answers: Mutex::new(answers.into()),
                    },
                )
                .unwrap()
                .build()
                .await
                .unwrap();

            // Cancel, then Escape or the close button, then an answer that
            // names no location.
            for _ in 0..3 {
                let response = save::Dialog::new().save_file().await;
                assert!(
                    matches!(response, Err(Error::Cancelled)),
                    "{:?}",
                    response.err()
                );
                assert_eq!(chosen_save_path(response), Ok(None));
            }
            assert_eq!(
                chosen_save_path(save::Dialog::new().save_file().await),
                Ok(Some(PathBuf::from("/workspace/a.rs")))
            );
            assert_eq!(
                chosen_save_path(save::Dialog::new().save_file().await),
                Err("Only local files are supported".into())
            );
            let response = save::Dialog::new().save_file().await;
            assert!(
                matches!(response, Err(Error::Save(_))),
                "{:?}",
                response.err()
            );
            assert_eq!(chosen_save_path(response), Err("save dialog failed".into()));

            for _ in 0..2 {
                let response = open::Dialog::new().open_file().await;
                assert!(
                    matches!(response, Err(Error::Cancelled)),
                    "{:?}",
                    response.err()
                );
                assert_eq!(chosen_path(response), Ok(None));
            }
            assert_eq!(
                chosen_path(open::Dialog::new().open_file().await),
                Ok(Some(PathBuf::from("/workspace/b.rs")))
            );
            let response = open::Dialog::new().open_file().await;
            assert!(
                matches!(response, Err(Error::Open(_))),
                "{:?}",
                response.err()
            );
            assert_eq!(chosen_path(response), Err("open dialog failed".into()));
        });
}
