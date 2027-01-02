use std::sync::{Arc, Mutex};

use iced_winit::platform_thread::spawn;

type Gone = Arc<Mutex<Vec<&'static str>>>;

struct Held(&'static str, Gone);

impl Drop for Held {
    fn drop(&mut self) {
        self.1.lock().unwrap().push(self.0);
    }
}

// A window that closed with a menu open disconnected from the compositor while
// the SCTK thread still had the menu's popup. Letting go of that sent a request
// on the freed connection, which crashed.
#[test]
fn a_thread_lets_go_of_the_display_after_all_that_speaks_on_it() {
    let gone = Gone::default();
    let held = |name| Held(name, gone.clone());
    let (display, connection, popup) = (held("display"), held("connection"), held("popup"));

    spawn(display, move || {
        let _connection = &connection;
        let _popup = popup;
    })
    .join()
    .unwrap();

    assert_eq!(*gone.lock().unwrap(), ["popup", "connection", "display"]);
}
